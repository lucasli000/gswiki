//! Skill catalogue and governance.
//!
//! Skills are procedural knowledge: *how* to do something. The graph holds
//! declarative knowledge: *what* something is. They are two forms of the same
//! expertise, and nothing connected them — 47 skills sat in the filesystem with
//! no index, no currency information and no way to tell whether two of them
//! prescribed the same thing.
//!
//! Two deliberate boundaries:
//!
//! 1. **Skills do not enter `knowledge_object`.** 835 KB of instructions would
//!    dominate retrieval for queries that want facts, and a skill body returned
//!    as a search result is a prompt-injection surface. Skills live in their own
//!    tables and are reached through `search`, never through knowledge search.
//! 2. **The body is never indexed.** Only name, description, trigger words and
//!    references are searchable. `read_body` is a separate, explicit action — the
//!    agent asks for the instructions rather than receiving them unbidden.
//!
//! Governance signals are the ones that actually exist. Measured across the 47
//! skills: none declares a review date, one has no description, and 29 trigger
//! words are claimed by more than one skill. Rather than invent a metric, the
//! state names those facts.

use crate::{EngineError, Result, Store};
use chrono::{DateTime, Utc};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Parser revision. Bumped whenever extraction changes, so a smarter extractor
/// re-processes existing rows instead of being masked by an unchanged body hash.
/// This is the same discipline the search index uses for its ranking version.
pub const PARSER_VERSION: u32 = 3;

/// A skill whose last declared review is older than this is reported stale.
/// The value is deliberately generous: procedural knowledge ages slower than
/// facts, and a false alarm trains people to ignore the report.
pub const REVIEW_INTERVAL_DAYS: i64 = 180;

/// Reference kinds extracted from a skill body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    /// A filesystem path, which may resolve to an indexed document.
    File,
    /// Another skill named in the body.
    Skill,
    /// A tool the skill depends on.
    Tool,
}

impl ReferenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Skill => "skill",
            Self::Tool => "tool",
        }
    }
}

/// One parsed skill file. Parsing is pure so it can be tested without a store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedSkill {
    pub harness_id: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub body_hash: String,
    pub body_chars: u64,
    /// False when the skill sets `disable-model-invocation`, meaning it exists
    /// for a CLI path and must not be offered to model discovery.
    pub model_invocable: bool,
    pub declared_version: Option<String>,
    /// ISO date when declared. Absent for every skill today.
    pub valid_until: Option<String>,
    /// ISO date of the last declared review. Absent for every skill today.
    pub reviewed_at: Option<String>,
    pub declared_sources: Vec<String>,
    pub triggers: Vec<String>,
    pub references: Vec<(ReferenceKind, String)>,
}

/// What one import pass did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportReport {
    pub scanned: u64,
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
    /// Rows removed because the skill file no longer exists.
    pub pruned: u64,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub skill_id: String,
    /// Which harness owns this file: `dsh`, `claude`, or an operator-supplied id.
    pub harness_id: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub body_chars: i64,
    pub model_invocable: bool,
    pub declared_version: Option<String>,
    pub valid_until: Option<String>,
    pub reviewed_at: Option<String>,
    pub triggers: Vec<String>,
    pub imported_at: String,
}

impl Skill {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            skill_id: row.get(0)?,
            harness_id: row.get(1)?,
            name: row.get(2)?,
            description: row.get(3)?,
            path: row.get(4)?,
            body_chars: row.get(5)?,
            model_invocable: row.get::<_, i64>(6)? != 0,
            declared_version: row.get(7)?,
            valid_until: row.get(8)?,
            reviewed_at: row.get(9)?,
            triggers: Vec::new(),
            imported_at: row.get(10)?,
        })
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Split a `---` frontmatter block from the body.
fn split_frontmatter(text: &str) -> (Option<String>, String) {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !trimmed.starts_with("---") {
        // Some files put the H1 above the frontmatter. It is still frontmatter, so
        // find the first `---` line near the top rather than discarding the metadata.
        if let Some(found) = leading_frontmatter(trimmed) {
            return found;
        }
        return (None, trimmed.to_owned());
    }
    let after_first = match trimmed.find('\n') {
        Some(index) => &trimmed[index + 1..],
        None => return (None, trimmed.to_owned()),
    };
    match after_first.find("\n---") {
        Some(index) => (
            Some(after_first[..index].to_owned()),
            after_first[index + 4..]
                .trim_start_matches(['\n', '\r'])
                .to_owned(),
        ),
        None => (None, trimmed.to_owned()),
    }
}

/// Find a frontmatter block that starts after leading content.
///
/// Only the first few lines are searched: a `---` further down is a horizontal rule
/// in the body, not metadata. The leading content is kept as body text so heading and
/// prose extraction still sees it.
fn leading_frontmatter(text: &str) -> Option<(Option<String>, String)> {
    const MAX_LEADING_LINES: usize = 4;
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index > MAX_LEADING_LINES {
            return None;
        }
        let trimmed_line = line.trim_end();
        if trimmed_line == "---" {
            let rest = &text[offset + line.len()..];
            let end = rest.find("\n---")?;
            let front = &rest[..end];
            // Require a known key so a body rule is not mistaken for metadata.
            if !(front.contains("name:") || front.contains("description:")) {
                return None;
            }
            let body = rest[end + 4..].trim_start_matches(['\n', '\r']);
            // The leading content stays part of the body.
            let prefix = &text[..offset];
            return Some((Some(front.to_owned()), format!("{prefix}{body}")));
        }
        // Only a title and blank lines may precede the block. Anything else means the
        // `---` is a horizontal rule in prose, not metadata.
        if !(trimmed_line.is_empty() || trimmed_line.starts_with('#')) {
            return None;
        }
        offset += line.len();
    }
    None
}

/// Read one scalar key from the frontmatter.
///
/// The frontmatter is a small YAML subset; pulling in a full parser for seven
/// known keys would be more moving parts than the data justifies.
fn front_value(front: &str, key: &str) -> Option<String> {
    let lines: Vec<&str> = front.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let line = line.trim_end();
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let value = rest.trim();
        // Block scalar: the value is the indented lines that follow.
        if matches!(value, ">" | ">-" | "|" | "|-" | ">+" | "|+") {
            let folded = value.starts_with('>');
            let mut collected: Vec<String> = Vec::new();
            for following in lines.iter().skip(index + 1) {
                if following.trim().is_empty() {
                    collected.push(String::new());
                    continue;
                }
                if !following.starts_with(' ') && !following.starts_with('\t') {
                    break;
                }
                collected.push(following.trim().to_owned());
            }
            while collected.last().is_some_and(|line| line.is_empty()) {
                collected.pop();
            }
            let joined = if folded {
                collected.join(" ")
            } else {
                collected.join("\n")
            };
            let joined = joined.trim();
            return (!joined.is_empty()).then(|| joined.to_owned());
        }
        let value = value.trim_matches('"').trim_matches('\'').trim();
        if value.is_empty() {
            return None;
        }
        return Some(value.to_owned());
    }
    None
}

/// Read a list-valued key, supporting both `[a, b]` and `- a` block forms.
fn front_list(front: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut collecting = false;
    for line in front.lines() {
        let trimmed = line.trim_end();
        if let Some(rest) = trimmed.strip_prefix(key) {
            if let Some(rest) = rest.trim_start().strip_prefix(':') {
                let inline = rest.trim();
                if inline.starts_with('[') {
                    for part in inline.trim_matches(['[', ']']).split(',') {
                        let value = part.trim().trim_matches('"').trim_matches('\'');
                        if !value.is_empty() {
                            out.push(value.to_owned());
                        }
                    }
                    return out;
                }
                collecting = true;
                continue;
            }
        }
        if collecting {
            let trimmed = line.trim_start();
            if let Some(value) = trimmed.strip_prefix("- ") {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    out.push(value.to_owned());
                }
            } else if !line.starts_with(' ') && !line.is_empty() {
                break;
            }
        }
    }
    out
}

/// Trigger words declared in the body as `触发词：a、b、c`.
///
/// Trigger words are the discovery contract, so they are parsed strictly from
/// the declared line rather than guessed from the prose.
pub fn extract_triggers(body: &str) -> Vec<String> {
    let mut triggers = Vec::new();
    for line in body.lines() {
        // A description can mention the label in prose before the real list
        // ("...枚举滞后。触发词：..."), so the last occurrence on the line is the
        // declaration. Taking the first one swallowed prose into the trigger set
        // and manufactured trigger words that appear nowhere as declarations.
        let Some(index) = line.rfind("触发词") else {
            continue;
        };
        let rest = &line[index..];
        // Skip the label itself and any following separator.
        let payload = match rest.find(['：', ':']) {
            Some(position) => {
                let separator = rest[position..].chars().next().unwrap_or(':');
                &rest[position + separator.len_utf8()..]
            }
            None => continue,
        };
        // The declaration ends at a sentence stop; anything after belongs to prose.
        let payload = payload
            .find('。')
            .map(|end| &payload[..end])
            .unwrap_or(payload);
        for part in payload.split(['、', '，', ',', '/', '；', ';']) {
            let value = part
                .trim()
                .trim_matches('`')
                .trim_matches('。')
                .trim_matches('"')
                .trim_end_matches('等');
            if value.chars().count() >= 2 && value.chars().count() <= 24 {
                triggers.push(value.to_owned());
            }
        }
        // One declaration line is the convention; stop at the first hit.
        if !triggers.is_empty() {
            break;
        }
    }
    triggers.sort();
    triggers.dedup();
    triggers
}

/// File extensions that denote a real artefact rather than prose or a regex.
const FILE_EXTENSIONS: &[&str] = &[
    "md", "markdown", "txt", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "rs", "go", "java",
    "json", "jsonl", "yml", "yaml", "toml", "ini", "cfg", "sh", "bash", "zsh", "sql", "db",
    "sqlite", "csv", "tsv", "xlsx", "pptx", "pdf", "html", "css", "xml", "log",
];

/// File paths the body points at.
///
/// A bare "starts with /" test is not enough: prose has full-width punctuation
/// glued to paths, `sed` regexes look like `/.first/g`, and line-number suffixes
/// like `file.ts:45-54` are not part of the path. Each of those was producing
/// references that could never resolve, which made the resolution rate look like a
/// matcher problem when most of it was an extraction problem.
fn extract_file_refs(body: &str) -> Vec<String> {
    let mut refs = BTreeSet::new();
    for raw in body.split(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '`' | ')' | '(' | '"' | '\'' | '，' | '。' | '；' | '、' | '）' | '（' | '|'
            )
    }) {
        let mut token = raw.trim();
        // Strip a trailing line-range or line-number citation.
        if let Some((head, tail)) = token.rsplit_once(':') {
            let looks_like_line = tail
                .split('-')
                .all(|part| part.chars().all(|c| c.is_ascii_digit()) && !part.is_empty());
            if looks_like_line {
                token = head;
            }
        }
        let token = token.trim_end_matches([',', ';', ':', '.', '、', '。', '）', '」']);
        if !(token.starts_with('/') || token.starts_with("~/")) {
            continue;
        }
        // Full-width characters mean prose was concatenated onto the path.
        if token.chars().any(|c| {
            ('\u{3000}'..='\u{303f}').contains(&c) || ('\u{ff00}'..='\u{ffef}').contains(&c)
        }) {
            continue;
        }
        // A `sed`-style pattern such as /.first/g has no extension separator.
        let Some((_, extension)) = token.rsplit_once('.') else {
            continue;
        };
        let extension = extension.to_ascii_lowercase();
        let extension: String = extension
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        if !FILE_EXTENSIONS.contains(&extension.as_str()) {
            continue;
        }
        // Every path segment must look like a name, not a regex or prose fragment.
        let segments: Vec<&str> = token.split('/').filter(|part| !part.is_empty()).collect();
        if segments.is_empty() {
            continue;
        }
        let plausible = segments.iter().enumerate().all(|(index, segment)| {
            segment.chars().all(|c| {
                c.is_alphanumeric()
                    || matches!(c, '_' | '-' | '.' | '@' | '+')
                    // `~` only appears as the leading home marker.
                    || (index == 0 && c == '~')
            })
        });
        if !plausible || token.chars().count() > 200 {
            continue;
        }
        refs.insert(token.to_owned());
    }
    refs.into_iter().collect()
}

/// Other skills referenced by name. A name is accepted when it matches a known
/// skill directory, which is resolved by the caller through `known`.
fn extract_skill_refs(body: &str, known: &BTreeSet<String>) -> Vec<String> {
    let mut refs = BTreeSet::new();
    for name in known {
        if body.contains(name.as_str()) {
            refs.insert(name.clone());
        }
    }
    refs.into_iter().collect()
}

/// Parse one skill file.
pub fn parse_skill(text: &str, path: &str, known_skills: &BTreeSet<String>) -> ParsedSkill {
    let (front, body) = split_frontmatter(text);
    let front = front.unwrap_or_default();
    let body = body.as_str();
    let fallback_name = Path::new(path)
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("unnamed")
        .to_owned();
    let name = front_value(&front, "name").unwrap_or(fallback_name);
    let description = front_value(&front, "description").unwrap_or_default();
    let model_invocable = !matches!(
        front_value(&front, "disable-model-invocation").as_deref(),
        Some("true") | Some("yes") | Some("1")
    );
    let mut triggers = extract_triggers(body);
    if triggers.is_empty() {
        // Descriptions carry `触发词：` too in some files; fall back to it.
        triggers = extract_triggers(&front);
    }
    let mut references: Vec<(ReferenceKind, String)> = Vec::new();
    for file in extract_file_refs(body) {
        references.push((ReferenceKind::File, file));
    }
    for skill in extract_skill_refs(body, known_skills) {
        if skill != name {
            references.push((ReferenceKind::Skill, skill));
        }
    }
    references.sort();
    references.dedup();

    let hash = format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())));
    ParsedSkill {
        // Replaced by the caller with the owning harness; parsing is pure and does
        // not know where the file came from.
        harness_id: String::new(),
        name,
        description,
        path: path.to_owned(),
        body_hash: hash,
        body_chars: body.chars().count() as u64,
        model_invocable,
        declared_version: front_value(&front, "version"),
        valid_until: front_value(&front, "valid_until"),
        reviewed_at: front_value(&front, "reviewed_at"),
        declared_sources: front_list(&front, "sources"),
        triggers,
        references,
    }
}

/// One harness and where it keeps its skills.
///
/// SKILL.md is a shared convention rather than a DSH-specific format, so the
/// catalogue is namespaced by harness. The same name appearing in two harnesses is
/// two skills: they can diverge, and merging them by name would silently pick one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSource {
    pub harness_id: String,
    pub root: std::path::PathBuf,
}

impl SkillSource {
    pub fn new(harness_id: impl Into<String>, root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            harness_id: harness_id.into(),
            root: root.into(),
        }
    }
}

/// Sources for the harnesses present on this machine.
///
/// Discovery is explicit rather than a filesystem crawl: a crawl picks up skills
/// vendored inside tool packages, which are dependencies, not the operator's own
/// procedures.
pub fn default_sources() -> Vec<SkillSource> {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        ("dsh", format!("{home}/.dsh/skills")),
        ("claude", format!("{home}/.claude/skills")),
    ];
    candidates
        .into_iter()
        .filter(|(_, path)| Path::new(path).is_dir())
        .map(|(harness, path)| SkillSource::new(harness, path))
        .collect()
}

/// Discover `*/SKILL.md` under a root directory.
fn discover(root: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    let entries = std::fs::read_dir(root).map_err(|error| {
        EngineError::InvalidData(format!("read skills directory {}: {error}", root.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| EngineError::InvalidData(error.to_string()))?;
        let candidate = entry.path().join("SKILL.md");
        if candidate.is_file() {
            files.push(candidate);
        }
    }
    files.sort();
    Ok(files)
}

fn skill_id_for(harness_id: &str, name: &str) -> String {
    format!(
        "skl_{}",
        &hex::encode(Sha256::digest(format!("{harness_id}/{name}").as_bytes()))[..20]
    )
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// Scan a skills directory and upsert the catalogue.
///
/// Idempotent: unchanged bodies are counted and skipped. Idempotency is keyed on
/// the body hash, so a description edit alone still counts as an update.
pub fn import(store: &Store, sources: &[SkillSource], dry_run: bool) -> Result<ImportReport> {
    if sources.is_empty() {
        // Safety interlock: pruning with nothing scanned would delete every row.
        return Err(EngineError::InvalidData(
            "no harness skill directories to import".into(),
        ));
    }
    let mut report = ImportReport::default();
    let now = Utc::now().to_rfc3339();
    // Only harnesses whose directory was readable may have rows pruned.
    let mut scanned: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for source in sources {
        if !source.root.is_dir() {
            report.failed.push(format!(
                "{}: harness root {} does not exist",
                source.harness_id,
                source.root.display()
            ));
            continue;
        }
        import_source(store, source, dry_run, &now, &mut report)?;
        scanned.insert(source.harness_id.clone());
    }

    let pruned = if dry_run || scanned.is_empty() {
        0
    } else {
        prune_missing(store, &scanned)?
    };
    report.pruned = pruned;

    if !dry_run {
        rebuild_state(store)?;
        rebuild_domains(store)?;
    }
    Ok(report)
}

/// Remove catalogue rows whose skill file no longer exists.
///
/// A skill deleted from disk kept its triggers and its governance state, so it
/// appeared in search and manufactured conflicts against live skills.
fn prune_missing(store: &Store, scanned: &std::collections::BTreeSet<String>) -> Result<u64> {
    let mut missing = Vec::new();
    {
        let mut statement = store
            .connection()
            .prepare("SELECT skill_id, harness_id, path FROM canonical_skill")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (skill_id, harness_id, path) = row?;
            // A harness that was not scanned this run keeps its rows: an
            // unavailable directory is not evidence the skills were deleted.
            if !scanned.contains(&harness_id) {
                continue;
            }
            if !Path::new(&path).is_file() {
                missing.push((skill_id, path));
            }
        }
    }
    let mut pruned = 0_u64;
    for (skill_id, _) in &missing {
        for table in [
            "canonical_skill",
            "canonical_skill_trigger",
            "canonical_skill_reference",
            "canonical_skill_state",
            "canonical_skill_domain",
            "canonical_skill_review",
        ] {
            store.connection().execute(
                &format!("DELETE FROM {table} WHERE skill_id = ?1"),
                [skill_id],
            )?;
        }
        pruned += 1;
    }
    Ok(pruned)
}

fn import_source(
    store: &Store,
    source: &SkillSource,
    dry_run: bool,
    now: &str,
    report: &mut ImportReport,
) -> Result<()> {
    let files = discover(&source.root)?;
    // Cross-skill references only resolve within one harness: the same name in
    // another harness is a different procedure.
    let known: BTreeSet<String> = files
        .iter()
        .filter_map(|path| path.parent()?.file_name()?.to_str().map(str::to_owned))
        .collect();
    report.scanned += files.len() as u64;

    for file in files {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) => {
                report.failed.push(format!("{}: {error}", file.display()));
                continue;
            }
        };
        let mut parsed = parse_skill(&text, &file.to_string_lossy(), &known);
        parsed.harness_id = source.harness_id.clone();
        let previous: Option<(String, i64)> = store
            .connection()
            .query_row(
                "SELECT body_hash, parser_version FROM canonical_skill
                 WHERE harness_id = ?1 AND name = ?2",
                params![parsed.harness_id, parsed.name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        let content_changed = previous
            .as_ref()
            .map(|(hash, _)| hash != &parsed.body_hash)
            .unwrap_or(false);
        let row_unchanged = previous.as_ref().map(|(hash, version)| {
            hash == &parsed.body_hash && *version == i64::from(PARSER_VERSION)
        }) == Some(true);
        if row_unchanged {
            report.unchanged += 1;
        } else if previous.is_some() {
            report.updated += 1;
        } else {
            report.inserted += 1;
        }
        if dry_run {
            continue;
        }

        let skill_id = skill_id_for(&parsed.harness_id, &parsed.name);
        if !row_unchanged {
            store.connection().execute(
                "INSERT INTO canonical_skill(
                skill_id, harness_id, name, description, path, body_hash, body_chars,
                model_invocable, declared_version, valid_until, reviewed_at,
                declared_sources, parser_version, imported_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(harness_id, name) DO UPDATE SET
                description=excluded.description,
                path=excluded.path,
                body_hash=excluded.body_hash,
                body_chars=excluded.body_chars,
                model_invocable=excluded.model_invocable,
                declared_version=excluded.declared_version,
                valid_until=excluded.valid_until,
                reviewed_at=excluded.reviewed_at,
                declared_sources=excluded.declared_sources,
                parser_version=excluded.parser_version,
                updated_at=excluded.updated_at",
                params![
                    skill_id,
                    parsed.harness_id,
                    parsed.name,
                    parsed.description,
                    parsed.path,
                    parsed.body_hash,
                    parsed.body_chars as i64,
                    i64::from(parsed.model_invocable),
                    parsed.declared_version,
                    parsed.valid_until,
                    parsed.reviewed_at,
                    serde_json::to_string(&parsed.declared_sources).unwrap_or_else(|_| "[]".into()),
                    i64::from(PARSER_VERSION),
                    now,
                    now
                ],
            )?;
        }

        let skill_id: String = store.connection().query_row(
            "SELECT skill_id FROM canonical_skill WHERE harness_id = ?1 AND name = ?2",
            params![parsed.harness_id, parsed.name],
            |row| row.get(0),
        )?;
        store.connection().execute(
            "DELETE FROM canonical_skill_trigger WHERE skill_id = ?1",
            [&skill_id],
        )?;
        for trigger in &parsed.triggers {
            store.connection().execute(
                "INSERT OR IGNORE INTO canonical_skill_trigger(trigger, skill_id) VALUES (?1,?2)",
                params![trigger, skill_id],
            )?;
        }
        if content_changed {
            // A changed body is the only review evidence this corpus can prove:
            // the file was edited, so someone looked at it.
            store.connection().execute(
                "INSERT OR IGNORE INTO canonical_skill_review(skill_id, reviewed_at, source)
                 VALUES (?1,?2,'content_change')",
                params![skill_id, now],
            )?;
        }
        store.connection().execute(
            "DELETE FROM canonical_skill_reference WHERE skill_id = ?1",
            [&skill_id],
        )?;
        for (kind, value) in &parsed.references {
            let resolved = resolve_reference(store, *kind, value)?;
            store.connection().execute(
                "INSERT OR IGNORE INTO canonical_skill_reference(
                    skill_id, ref_kind, ref_value, resolved_id
                 ) VALUES (?1,?2,?3,?4)",
                params![skill_id, kind.as_str(), value, resolved],
            )?;
        }
    }

    Ok(())
}

/// Resolve a reference to a knowledge object when possible.
///
/// File references resolve by exact source path or by unique file name. A name
/// that matches several documents is left unresolved: a wrong link is worse than
/// no link when the consumer is deciding whether a skill applies.
fn resolve_reference(store: &Store, kind: ReferenceKind, value: &str) -> Result<Option<String>> {
    match kind {
        ReferenceKind::File => {
            let expanded = value.replace('~', &home_prefix());
            let exact: Option<String> = store
                .connection()
                .query_row(
                    "SELECT knowledge_id FROM canonical_document_section
                     WHERE document_id IN (SELECT document_id FROM canonical_document WHERE source_path = ?1)
                       AND knowledge_id IS NOT NULL LIMIT 1",
                    [&expanded],
                    |row| row.get(0),
                )
                .ok();
            if exact.is_some() {
                return Ok(exact);
            }
            let file_name = expanded.rsplit('/').next().unwrap_or(&expanded);
            if file_name.is_empty() {
                return Ok(None);
            }
            let pattern = format!("%/{file_name}");
            let mut statement = store.connection().prepare(
                "SELECT d.document_id FROM canonical_document d WHERE d.source_path LIKE ?1 LIMIT 2",
            )?;
            let rows = statement.query_map([&pattern], |row| row.get::<_, String>(0))?;
            let mut documents = Vec::new();
            for row in rows {
                documents.push(row?);
            }
            if documents.len() != 1 {
                return Ok(None);
            }
            Ok(store
                .connection()
                .query_row(
                    "SELECT knowledge_id FROM canonical_document_section
                     WHERE document_id = ?1 AND knowledge_id IS NOT NULL LIMIT 1",
                    [&documents[0]],
                    |row| row.get(0),
                )
                .ok())
        }
        ReferenceKind::Skill => {
            let target: Option<String> = store
                .connection()
                .query_row(
                    "SELECT skill_id FROM canonical_skill WHERE name = ?1",
                    [value],
                    |row| row.get(0),
                )
                .ok();
            Ok(target)
        }
        ReferenceKind::Tool => Ok(None),
    }
}

fn home_prefix() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "~".into())
}

// ---------------------------------------------------------------------------
// Query
// ---------------------------------------------------------------------------

/// All skills, optionally filtered to model-invocable ones.
pub fn list(store: &Store, model_invocable_only: bool) -> Result<Vec<Skill>> {
    let mut statement = store.connection().prepare(
        "SELECT skill_id, harness_id, name, description, path, body_chars,
                model_invocable, declared_version, valid_until, reviewed_at, imported_at
         FROM canonical_skill
         WHERE (?1 = 0 OR model_invocable = 1)
         ORDER BY harness_id, name",
    )?;
    let rows = statement.query_map([i64::from(model_invocable_only)], Skill::from_row)?;
    let mut skills = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    let triggers = trigger_map(store)?;
    for skill in &mut skills {
        skill.triggers = triggers.get(&skill.skill_id).cloned().unwrap_or_default();
    }
    Ok(skills)
}

fn trigger_map(store: &Store) -> Result<BTreeMap<String, Vec<String>>> {
    let mut statement = store
        .connection()
        .prepare("SELECT skill_id, trigger FROM canonical_skill_trigger ORDER BY trigger")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        let (skill_id, trigger) = row?;
        map.entry(skill_id).or_default().push(trigger);
    }
    Ok(map)
}

/// One ranked skill hit. Carries the pointer, never the body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillHit {
    pub skill_id: String,
    pub harness_id: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub score: f64,
    /// Why this skill matched, so the caller can judge without loading it.
    pub matched_on: String,
    pub triggers: Vec<String>,
    pub state: String,
    pub usability: f64,
}

/// Split a query into searchable terms.
///
/// CJK is written without spaces, so a phrase never matches as one token. Latin
/// and numeric runs are kept whole; CJK runs also yield bigrams, which is the
/// shortest unit that still carries meaning without a dictionary.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut latin = String::new();
    let mut cjk: Vec<char> = Vec::new();

    let flush_latin = |latin: &mut String, terms: &mut Vec<String>| {
        let value = latin.trim().to_lowercase();
        if value.chars().count() >= 2 {
            terms.push(value);
        }
        latin.clear();
    };
    let flush_cjk = |cjk: &mut Vec<char>, terms: &mut Vec<String>| {
        if cjk.len() >= 4 {
            for window in cjk.windows(2) {
                terms.push(window.iter().collect());
            }
        } else if !cjk.is_empty() {
            terms.push(cjk.iter().collect());
        }
        cjk.clear();
    };

    for character in query.chars() {
        let is_cjk = ('\u{3400}'..='\u{4dbf}').contains(&character)
            || ('\u{4e00}'..='\u{9fff}').contains(&character);
        if is_cjk {
            flush_latin(&mut latin, &mut terms);
            cjk.push(character);
        } else if character.is_alphanumeric() || character == '_' || character == '-' {
            flush_cjk(&mut cjk, &mut terms);
            latin.push(character);
        } else {
            flush_latin(&mut latin, &mut terms);
            flush_cjk(&mut cjk, &mut terms);
        }
    }
    flush_latin(&mut latin, &mut terms);
    flush_cjk(&mut cjk, &mut terms);
    terms.sort();
    terms.dedup();
    terms
}

/// Rank skills against a query.
///
/// Scoring is intentionally simple: over 47 rows a full-text index would be more
/// machinery than data. Name and trigger equality outrank substring matches,
/// because those are the two contracts authors actually wrote.
pub fn search(store: &Store, query: &str, limit: u32) -> Result<Vec<SkillHit>> {
    search_filtered(store, query, limit, None, None)
}

/// Search restricted to a harness or a domain.
///
/// The harness is a domain because it is the boundary within which a procedure is
/// valid: the same name under `dsh` and `claude` are different skills, and a caller
/// asking "what can this harness do" must not receive the other harness's version.
pub fn search_filtered(
    store: &Store,
    query: &str,
    limit: u32,
    harness: Option<&str>,
    domain: Option<&str>,
) -> Result<Vec<SkillHit>> {
    let terms = query_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let skills = list(store, true)?;
    let states = state_map(store)?;
    // Which skills belong to the requested domain, loaded once.
    let domain_members: Option<BTreeSet<String>> = match domain {
        Some(domain) => {
            let mut statement = store
                .connection()
                .prepare("SELECT skill_id FROM canonical_skill_domain WHERE domain = ?1")?;
            let rows = statement.query_map([domain], |row| row.get::<_, String>(0))?;
            let mut members = BTreeSet::new();
            for row in rows {
                members.insert(row?);
            }
            Some(members)
        }
        None => None,
    };
    let mut hits = Vec::new();
    for skill in skills {
        let name = skill.name.to_lowercase();
        let description = skill.description.to_lowercase();
        let triggers: Vec<String> = skill.triggers.iter().map(|t| t.to_lowercase()).collect();
        let mut score: f64 = 0.0;
        let mut matched_on = String::new();
        // Best term wins: a query is a bag of terms, and one precise hit is worth
        // more than several fuzzy ones.
        for term in &terms {
            let (term_score, term_source) = if name == *term {
                (1.0, "name")
            } else if triggers.iter().any(|trigger| trigger == term) {
                (0.95, "trigger")
            } else if triggers
                .iter()
                .any(|trigger| trigger.contains(term.as_str()))
            {
                (0.8, "trigger")
            } else if name.contains(term.as_str()) {
                (0.75, "name")
            } else if description.contains(term.as_str()) {
                (0.6, "description")
            } else {
                (0.0, "")
            };
            if term_score > score {
                score = term_score;
                matched_on = term_source.to_owned();
            }
        }
        if score == 0.0 {
            continue;
        }
        let (state, usability) = states
            .get(&skill.skill_id)
            .cloned()
            .unwrap_or(("unknown".into(), 0.5));
        if !skill.model_invocable {
            continue;
        }
        if let Some(harness) = harness {
            if skill.harness_id != harness {
                continue;
            }
        }
        if let Some(members) = &domain_members {
            if !members.contains(&skill.skill_id) {
                continue;
            }
        }
        hits.push(SkillHit {
            skill_id: skill.skill_id,
            harness_id: skill.harness_id,
            name: skill.name,
            description: skill.description,
            path: skill.path,
            score: score * usability.max(0.2),
            matched_on,
            triggers: skill.triggers,
            state,
            usability,
        });
    }
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit.clamp(1, 50) as usize);
    Ok(hits)
}

/// Read a skill body. Separate from search on purpose: instructions are loaded
/// deliberately, never attached to a knowledge result.
pub fn read_body(store: &Store, skill_id: &str) -> Result<(String, String)> {
    let (harness_id, path): (String, String) = store
        .connection()
        .query_row(
            "SELECT harness_id, path FROM canonical_skill WHERE skill_id = ?1",
            [skill_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| EngineError::NotFound(format!("skill {skill_id}")))?;
    // The stored path is data, not a capability: confine the read to the owning
    // harness's skills directory so a tampered row cannot read arbitrary files.
    let root = default_sources()
        .into_iter()
        .find(|source| source.harness_id == harness_id)
        .map(|source| source.root)
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "harness {harness_id} has no configured skills root"
            ))
        })?;
    let resolved = std::fs::canonicalize(&path)
        .map_err(|error| EngineError::InvalidData(format!("read skill body {path}: {error}")))?;
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    if !resolved.starts_with(&root) {
        return Err(EngineError::InvalidData(format!(
            "skill {skill_id} path escapes its harness root"
        )));
    }
    let body = std::fs::read_to_string(&resolved).map_err(|error| {
        EngineError::InvalidData(format!("read skill body {}: {error}", resolved.display()))
    })?;
    Ok((path, body))
}

/// Skills whose file references resolved to this knowledge object.
pub fn skills_for_knowledge(store: &Store, knowledge_id: &str) -> Result<Vec<SkillHit>> {
    let mut statement = store.connection().prepare(
        "SELECT s.skill_id, s.harness_id, s.name, s.description, s.path, s.model_invocable
         FROM canonical_skill_reference r
         JOIN canonical_skill s ON s.skill_id = r.skill_id
         WHERE r.resolved_id = ?1 AND s.model_invocable = 1",
    )?;
    let rows = statement.query_map([knowledge_id], |row| {
        Ok(Skill {
            skill_id: row.get(0)?,
            harness_id: row.get(1)?,
            name: row.get(2)?,
            description: row.get(3)?,
            path: row.get(4)?,
            body_chars: 0,
            model_invocable: row.get::<_, i64>(5)? != 0,
            declared_version: None,
            valid_until: None,
            reviewed_at: None,
            triggers: Vec::new(),
            imported_at: String::new(),
        })
    })?;
    let states = state_map(store)?;
    let mut hits = Vec::new();
    for skill in rows {
        let skill = skill?;
        let (state, usability) = states
            .get(&skill.skill_id)
            .cloned()
            .unwrap_or(("unknown".into(), 0.5));
        hits.push(SkillHit {
            skill_id: skill.skill_id,
            harness_id: skill.harness_id,
            name: skill.name,
            description: skill.description,
            path: skill.path,
            score: 0.7 * usability.max(0.2),
            matched_on: "knowledge_reference".into(),
            triggers: Vec::new(),
            state,
            usability,
        });
    }
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(hits)
}

fn state_map(store: &Store) -> Result<BTreeMap<String, (String, f64)>> {
    let mut statement = store
        .connection()
        .prepare("SELECT skill_id, state, usability FROM canonical_skill_state")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (row.get::<_, String>(1)?, row.get::<_, f64>(2)?),
        ))
    })?;
    Ok(rows.collect::<std::result::Result<BTreeMap<_, _>, _>>()?)
}

// ---------------------------------------------------------------------------
// Governance
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillState {
    pub skill_id: String,
    pub name: String,
    /// Primary state. Several problems can co-exist; `reasons` lists all of them.
    pub state: String,
    pub usability: f64,
    pub reasons: Vec<String>,
    pub review_overdue_days: Option<i64>,
    pub conflicting_triggers: Vec<String>,
}

/// Governance state for one skill.
pub fn state_for(store: &Store, skill_id: &str) -> Result<Option<SkillState>> {
    let mut statement = store.connection().prepare(
        "SELECT s.skill_id, s.name, st.state, st.usability, st.reasons,
                st.review_overdue_days, st.conflicting_triggers
         FROM canonical_skill_state st
         JOIN canonical_skill s ON s.skill_id = st.skill_id
         WHERE st.skill_id = ?1",
    )?;
    let mut rows = statement.query_map([skill_id], |row| {
        let reasons: String = row.get(4)?;
        let conflicts: String = row.get(6)?;
        Ok(SkillState {
            skill_id: row.get(0)?,
            name: row.get(1)?,
            state: row.get(2)?,
            usability: row.get(3)?,
            reasons: serde_json::from_str(&reasons).unwrap_or_default(),
            review_overdue_days: row.get(5)?,
            conflicting_triggers: serde_json::from_str(&conflicts).unwrap_or_default(),
        })
    })?;
    Ok(rows.next().transpose()?)
}

/// Recompute governance state for every skill.
///
/// Every reason is a fact the catalogue can prove: a declared expiry, a missing
/// description, a trigger another skill also claims, or the absence of a declared
/// review date. Nothing is inferred from file timestamps, because the corpus was
/// installed in bulk and mtime would report a uniform, misleading age.
pub fn rebuild_state(store: &Store) -> Result<Vec<SkillState>> {
    let skills = list(store, false)?;
    let mut trigger_owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    {
        let mut statement = store
            .connection()
            .prepare("SELECT trigger, skill_id FROM canonical_skill_trigger")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (trigger, skill_id) = row?;
            trigger_owners.entry(trigger).or_default().push(skill_id);
        }
    }
    // Trigger competition only exists inside one harness: two catalogues never run
    // together, so the same word in each is not ambiguity.
    let invocable: BTreeMap<String, (bool, String)> = skills
        .iter()
        .map(|skill| {
            (
                skill.skill_id.clone(),
                (skill.model_invocable, skill.harness_id.clone()),
            )
        })
        .collect();

    let now: DateTime<Utc> = Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let now_iso = now.to_rfc3339();
    let mut states = Vec::new();

    for skill in &skills {
        let mut reasons = Vec::new();
        let mut conflicting = Vec::new();
        for trigger in &skill.triggers {
            let owners = trigger_owners.get(trigger).cloned().unwrap_or_default();
            // A conflict only matters for skills that compete for discovery: a
            // CLI-only skill cannot be picked by mistake.
            let competitors: Vec<&String> = owners
                .iter()
                .filter(|owner| **owner != skill.skill_id)
                .filter(|owner| {
                    invocable
                        .get(*owner)
                        .map(|(is_invocable, harness)| {
                            *is_invocable && *harness == skill.harness_id
                        })
                        .unwrap_or(false)
                })
                .collect();
            if skill.model_invocable && !competitors.is_empty() {
                conflicting.push(trigger.clone());
            }
        }
        let mut usability = 1.0_f64;
        let mut state = "ready";

        if skill.description.trim().is_empty() {
            state = "unlisted";
            usability *= 0.2;
            reasons.push("no description: trigger matching cannot reach this skill".to_owned());
        }
        if let Some(valid_until) = &skill.valid_until {
            if valid_until.as_str() < today.as_str() {
                state = "expired";
                usability *= 0.3;
                reasons.push(format!("declared valid_until {valid_until} has passed"));
            }
        } else {
            reasons.push("no declared expiry".to_owned());
        }

        let effective_review = match &skill.reviewed_at {
            Some(declared) => Some(declared.clone()),
            None => store
                .connection()
                .query_row(
                    "SELECT MAX(reviewed_at) FROM canonical_skill_review WHERE skill_id = ?1",
                    [&skill.skill_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten(),
        };
        let mut overdue = None;
        match &effective_review {
            Some(reviewed) => {
                if let Ok(parsed) = DateTime::parse_from_rfc3339(reviewed) {
                    let days = (now - parsed.with_timezone(&Utc)).num_days();
                    if days > REVIEW_INTERVAL_DAYS {
                        if state == "ready" {
                            state = "stale";
                        }
                        usability *= 0.75;
                        reasons.push(format!("last declared review was {days} days ago"));
                    }
                    overdue = Some(days.max(0));
                }
            }
            None => {
                usability *= 0.9;
                reasons.push("never declared a review date and content never changed".to_owned());
            }
        }

        if !conflicting.is_empty() {
            if state == "ready" {
                state = "conflicted";
            }
            usability *= 1.0 - 0.1 * (conflicting.len().min(3) as f64);
            reasons.push(format!(
                "{} trigger(s) also claimed by another invocable skill",
                conflicting.len()
            ));
        }
        if !skill.model_invocable {
            reasons.push("disabled for model invocation (CLI-only)".to_owned());
        }

        usability = usability.clamp(0.0, 1.0);
        store.connection().execute(
            "INSERT INTO canonical_skill_state(
                skill_id, state, usability, reasons, review_overdue_days,
                conflicting_triggers, computed_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(skill_id) DO UPDATE SET
                state=excluded.state,
                usability=excluded.usability,
                reasons=excluded.reasons,
                review_overdue_days=excluded.review_overdue_days,
                conflicting_triggers=excluded.conflicting_triggers,
                computed_at=excluded.computed_at",
            params![
                skill.skill_id,
                state,
                usability,
                serde_json::to_string(&reasons).unwrap_or_else(|_| "[]".into()),
                overdue,
                serde_json::to_string(&conflicting).unwrap_or_else(|_| "[]".into()),
                now_iso
            ],
        )?;
        states.push(SkillState {
            skill_id: skill.skill_id.clone(),
            name: skill.name.clone(),
            state: state.to_owned(),
            usability,
            reasons,
            review_overdue_days: overdue,
            conflicting_triggers: conflicting,
        });
    }
    Ok(states)
}

/// Record an explicit review declaration.
///
/// The catalogue never invents one: a review date means a person looked at the
/// skill, so it is supplied by them and stored beside any content-change evidence.
pub fn declare_review(store: &Store, skill_id: &str, reviewed_at: Option<&str>) -> Result<()> {
    let exists: bool = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM canonical_skill WHERE skill_id = ?1",
            [skill_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)?;
    if !exists {
        return Err(EngineError::NotFound(format!("skill {skill_id}")));
    }
    let reviewed_at = reviewed_at
        .map(str::to_owned)
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    store.connection().execute(
        "INSERT OR IGNORE INTO canonical_skill_review(skill_id, reviewed_at, source)
         VALUES (?1,?2,'declared')",
        params![skill_id, reviewed_at],
    )?;
    rebuild_state(store)?;
    Ok(())
}

/// Recompute skill domains.
///
/// Two sources, and the distinction matters:
///
/// - **harness** (weight 1.0) — the boundary within which the procedure is valid.
///   A dsh skill and a claude skill are not interchangeable even at the same name.
/// - **reference** (weight 0.6) — the business domain a skill operates on, inherited
///   from the knowledge objects it resolved to. Weaker, because it is derived.
pub fn rebuild_domains(store: &Store) -> Result<u64> {
    let now = Utc::now().to_rfc3339();
    let skills = list(store, false)?;
    let transaction = store.connection().unchecked_transaction()?;
    transaction.execute("DELETE FROM canonical_skill_domain", [])?;
    let mut written = 0_u64;
    {
        let mut insert = transaction.prepare(
            "INSERT INTO canonical_skill_domain(skill_id, domain, weight, method, updated_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(skill_id, domain) DO UPDATE SET
                weight=excluded.weight, method=excluded.method, updated_at=excluded.updated_at",
        )?;
        for skill in &skills {
            insert.execute(params![
                skill.skill_id,
                skill.harness_id,
                1.0_f64,
                "harness",
                now
            ])?;
            written += 1;

            // Business domain from the skill's own vocabulary. References resolve to
            // nothing for file citations, so waiting on them would leave every
            // skill outside any business domain.
            let corpus = format!(
                "{} {} {}",
                skill.name,
                skill.description,
                skill.triggers.join(" ")
            );
            for domain in crate::domain::domains_from_text(&corpus) {
                insert.execute(params![skill.skill_id, domain, 0.5_f64, "text", now])?;
                written += 1;
            }

            // Business domains inherited through resolved references.
            let mut statement = transaction.prepare(
                "SELECT DISTINCT d.domain, COUNT(*) AS hits
                 FROM canonical_skill_reference r
                 JOIN canonical_domain d ON d.knowledge_id = r.resolved_id
                 WHERE r.skill_id = ?1
                 GROUP BY d.domain ORDER BY hits DESC LIMIT 4",
            )?;
            let rows = statement.query_map([&skill.skill_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            let mut domains = Vec::new();
            for row in rows {
                domains.push(row?);
            }
            drop(statement);
            for (domain, hits) in domains {
                // More resolved references in a domain means stronger evidence,
                // capped so a skill with many citations does not dominate.
                let weight = (0.6_f64 + 0.05 * (hits.min(4) as f64)).min(0.8);
                insert.execute(params![skill.skill_id, domain, weight, "reference", now])?;
                written += 1;
            }
        }
    }
    transaction.commit()?;
    Ok(written)
}

/// Skills in a domain. The harness domain answers "what does this harness provide";
/// a business domain answers "what procedures cover this area".
pub fn in_domain(store: &Store, domain: &str) -> Result<Vec<SkillHit>> {
    let mut statement = store.connection().prepare(
        "SELECT s.skill_id, s.harness_id, s.name, s.description, s.path, d.weight, d.method
         FROM canonical_skill_domain d
         JOIN canonical_skill s ON s.skill_id = d.skill_id
         WHERE d.domain = ?1
         ORDER BY d.weight DESC, s.name",
    )?;
    let rows = statement.query_map([domain], |row| {
        Ok((
            Skill {
                skill_id: row.get(0)?,
                harness_id: row.get(1)?,
                name: row.get(2)?,
                description: row.get(3)?,
                path: row.get(4)?,
                body_chars: 0,
                model_invocable: true,
                declared_version: None,
                valid_until: None,
                reviewed_at: None,
                triggers: Vec::new(),
                imported_at: String::new(),
            },
            row.get::<_, f64>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let states = state_map(store)?;
    let mut hits = Vec::new();
    for row in rows {
        let (skill, weight, method) = row?;
        let (state, usability) = states
            .get(&skill.skill_id)
            .cloned()
            .unwrap_or(("unknown".into(), 0.5));
        hits.push(SkillHit {
            skill_id: skill.skill_id,
            harness_id: skill.harness_id,
            name: skill.name,
            description: skill.description,
            path: skill.path,
            score: weight * usability.max(0.2),
            matched_on: format!("domain:{method}"),
            triggers: Vec::new(),
            state,
            usability,
        });
    }
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(hits)
}

/// Governance report for one harness's catalogue.
///
/// Skills are harness-private, so the report is per harness rather than global:
/// averaging one harness's health into another's says nothing useful.
pub fn report_for_harness(store: &Store, harness: &str) -> Result<serde_json::Value> {
    let mut value = report(store)?;
    let total: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_skill WHERE harness_id = ?1",
        [harness],
        |row| row.get(0),
    )?;
    let invocable: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_skill WHERE harness_id = ?1 AND model_invocable = 1",
        [harness],
        |row| row.get(0),
    )?;
    let mut by_state = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT st.state, COUNT(*) FROM canonical_skill_state st
             JOIN canonical_skill s ON s.skill_id = st.skill_id
             WHERE s.harness_id = ?1 GROUP BY st.state ORDER BY 2 DESC",
        )?;
        let rows = statement.query_map([harness], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state, count) = row?;
            by_state.push(serde_json::json!({"state": state, "count": count}));
        }
    }
    let average: f64 = store
        .connection()
        .query_row(
            "SELECT COALESCE(AVG(st.usability), 0) FROM canonical_skill_state st
             JOIN canonical_skill s ON s.skill_id = st.skill_id WHERE s.harness_id = ?1",
            [harness],
            |row| row.get(0),
        )
        .unwrap_or(0.0);
    // Conflicts are recomputed for this harness: a trigger claimed by another
    // catalogue is not competition, because the two never run together.
    let mut conflicts = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT t.trigger, COUNT(*) AS n FROM canonical_skill_trigger t
             JOIN canonical_skill s ON s.skill_id = t.skill_id
             WHERE s.harness_id = ?1 AND s.model_invocable = 1
             GROUP BY t.trigger HAVING n > 1 ORDER BY n DESC, t.trigger LIMIT 50",
        )?;
        let rows = statement.query_map([harness], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (trigger, owners) = row?;
            conflicts.push(serde_json::json!({"trigger": trigger, "claimed_by": owners}));
        }
    }
    value["trigger_conflicts"] = serde_json::Value::Array(conflicts);
    value["harness_id"] = serde_json::Value::String(harness.to_owned());
    value["total"] = serde_json::json!(total);
    value["model_invocable"] = serde_json::json!(invocable);
    value["by_state"] = serde_json::Value::Array(by_state);
    value["average_usability"] = serde_json::json!(average);
    Ok(value)
}

/// Aggregate governance view.
pub fn report(store: &Store) -> Result<serde_json::Value> {
    let total: i64 =
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_skill", [], |row| row.get(0))?;
    let invocable: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_skill WHERE model_invocable = 1",
        [],
        |row| row.get(0),
    )?;
    let mut by_state = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT state, COUNT(*) FROM canonical_skill_state GROUP BY state ORDER BY 2 DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state, count) = row?;
            by_state.push(serde_json::json!({"state": state, "count": count}));
        }
    }
    let mut conflicts = Vec::new();
    {
        // Only invocable skills compete for discovery, and only within one harness.
        let mut statement = store.connection().prepare(
            "SELECT t.trigger, COUNT(*) AS n FROM canonical_skill_trigger t
             JOIN canonical_skill s ON s.skill_id = t.skill_id
             WHERE s.model_invocable = 1 AND (?1 = '' OR s.harness_id = ?1)
             GROUP BY t.trigger HAVING n > 1 ORDER BY n DESC, t.trigger LIMIT 50",
        )?;
        let rows = statement.query_map([""], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (trigger, owners) = row?;
            conflicts.push(serde_json::json!({"trigger": trigger, "claimed_by": owners}));
        }
    }
    let no_review: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_skill WHERE reviewed_at IS NULL",
        [],
        |row| row.get(0),
    )?;
    let references: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_skill_reference",
        [],
        |row| row.get(0),
    )?;
    // Resolution is reported per kind: one merged rate let a 100% skill-reference
    // rate hide a 0% file-reference rate.
    let mut by_kind = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT ref_kind, COUNT(*) AS total,
                    SUM(CASE WHEN resolved_id IS NOT NULL THEN 1 ELSE 0 END) AS resolved
             FROM canonical_skill_reference GROUP BY ref_kind ORDER BY total DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (kind, total, resolved) = row?;
            by_kind.push(serde_json::json!({
                "kind": kind,
                "total": total,
                "resolved": resolved,
                "rate": if total == 0 { 0.0 } else { resolved as f64 / total as f64 }
            }));
        }
    }
    let resolved_total: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_skill_reference WHERE resolved_id IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    let unresolved: i64 = references - resolved_total;
    let average_usability: f64 = store
        .connection()
        .query_row(
            "SELECT COALESCE(AVG(usability), 0) FROM canonical_skill_state",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0.0);

    let mut by_harness = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT harness_id, COUNT(*) FROM canonical_skill GROUP BY harness_id ORDER BY 2 DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (harness, count) = row?;
            by_harness.push(serde_json::json!({"harness": harness, "skills": count}));
        }
    }
    // The same name in two harnesses is informational only: skill catalogues are
    // per-harness and a procedure is not expected to exist in both.
    let mut shared_names = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT name, COUNT(DISTINCT harness_id) AS harnesses,
                    COUNT(DISTINCT body_hash) AS variants
             FROM canonical_skill GROUP BY name HAVING harnesses > 1
             ORDER BY variants DESC, name LIMIT 50",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (name, harnesses, variants) = row?;
            shared_names.push(serde_json::json!({
                "name": name,
                "harnesses": harnesses,
                "variants": variants
            }));
        }
    }

    let mut by_domain = Vec::new();
    {
        let mut statement = store.connection().prepare(
            "SELECT domain, method, COUNT(*) FROM canonical_skill_domain
             GROUP BY domain, method ORDER BY 3 DESC, domain",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (domain, method, count) = row?;
            by_domain.push(serde_json::json!({
                "domain": domain, "method": method, "skills": count
            }));
        }
    }

    Ok(serde_json::json!({
        "total": total,
        "model_invocable": invocable,
        "by_harness": by_harness,
        "by_domain": by_domain,
        // Informational: names that happen to exist in more than one catalogue.
        "shared_names": shared_names,
        "average_usability": average_usability,
        "with_declared_review": total - no_review,
        "references": references,
        "unresolved_references": unresolved,
        "references_by_kind": by_kind,
        "by_state": by_state,
        "trigger_conflicts": conflicts
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> BTreeSet<String> {
        ["memory-policy".to_owned(), "code-review".to_owned()]
            .into_iter()
            .collect()
    }

    #[test]
    fn parses_frontmatter_and_body() {
        let text = "---\nname: memory-policy\ndescription: 记忆策略\n---\n\n正文内容";
        let parsed = parse_skill(text, "/skills/memory-policy/SKILL.md", &known());
        assert_eq!(parsed.name, "memory-policy");
        assert_eq!(parsed.description, "记忆策略");
        assert!(parsed.model_invocable);
    }

    #[test]
    fn reads_frontmatter_that_follows_a_heading() {
        // Observed in the corpus: an H1 above the metadata block.
        let text = "# title\n\n---\nname: data-monitor\ndescription: 数据监察\n---\n\n正文";
        let parsed = parse_skill(text, "/skills/data-monitor/SKILL.md", &known());
        assert_eq!(parsed.name, "data-monitor");
        assert_eq!(parsed.description, "数据监察");
    }

    #[test]
    fn ignores_a_horizontal_rule_far_down_the_body() {
        let text = "# title\n正文\n---\nname: not-frontmatter\n---\n";
        let parsed = parse_skill(text, "/skills/memory-policy/SKILL.md", &known());
        // Falls back to the directory name rather than trusting a body rule.
        assert_eq!(parsed.name, "memory-policy");
        assert!(parsed.description.is_empty());
    }

    #[test]
    fn missing_frontmatter_falls_back_to_directory_name() {
        let text = "just a body";
        let parsed = parse_skill(text, "/skills/memory-policy/SKILL.md", &known());
        assert_eq!(parsed.name, "memory-policy");
        assert!(parsed.description.is_empty());
    }

    #[test]
    fn respects_disable_model_invocation() {
        let text = "---\nname: cli-only\ndisable-model-invocation: true\n---\nbody";
        let parsed = parse_skill(text, "/skills/cli-only/SKILL.md", &known());
        assert!(!parsed.model_invocable);
    }

    #[test]
    fn extracts_trigger_words_from_declaration() {
        let body = "触发词：记忆、沉淀、SM2、memory_write。其它说明";
        let triggers = extract_triggers(body);
        assert!(triggers.contains(&"记忆".to_owned()));
        assert!(triggers.contains(&"SM2".to_owned()));
        assert!(!triggers.contains(&"其它说明".to_owned()));
    }

    #[test]
    fn uses_the_last_declaration_on_a_line() {
        // Observed in the corpus: prose about triggers followed by the real list.
        let body = "枚举滞后。触发词：专属环境、专属测试环境。其他说明";
        let triggers = extract_triggers(body);
        assert!(
            !triggers.iter().any(|value| value.contains("枚举滞后")),
            "{triggers:?}"
        );
        assert!(
            triggers.contains(&"专属测试环境".to_owned()),
            "{triggers:?}"
        );
    }

    #[test]
    fn declaration_ends_at_a_sentence_stop() {
        let body = "触发词：路径、迁移。之后是另一句话。";
        let triggers = extract_triggers(body);
        assert_eq!(triggers, vec!["路径".to_owned(), "迁移".to_owned()]);
    }

    #[test]
    fn trigger_extraction_ignores_prose_mentions() {
        // The word appears in the body, but not as a declared trigger list.
        let body = "这里讨论触发词的作用，但没有声明清单。";
        assert!(extract_triggers(body).is_empty());
    }

    #[test]
    fn extracts_absolute_file_references_only() {
        let body = "见 `/home/example-user/notes/a.md` 和 docs/relative.md";
        let refs = extract_file_refs(body);
        assert!(refs.iter().any(|value| value.ends_with("a.md")));
        assert!(!refs.iter().any(|value| value.contains("relative")));
    }

    #[test]
    fn detects_cross_skill_references() {
        let body = "加载 memory-policy 获取细节";
        let refs = extract_skill_refs(body, &known());
        assert_eq!(refs, vec!["memory-policy".to_owned()]);
    }

    #[test]
    fn reads_block_scalar_descriptions() {
        // Observed in the corpus: `description: >` with the text on indented lines.
        let text = "---\nname: order-console\ndescription: >\n  Query orders on the console.\n  Eight workflows.\ncontext: other\n---\nbody";
        let parsed = parse_skill(text, "/skills/order-console/SKILL.md", &known());
        assert_eq!(
            parsed.description,
            "Query orders on the console. Eight workflows."
        );
    }

    #[test]
    fn reads_literal_block_descriptions() {
        let text = "---\nname: x\ndescription: |\n  line one\n  line two\n---\nbody";
        let parsed = parse_skill(text, "/skills/x/SKILL.md", &known());
        assert_eq!(parsed.description, "line one\nline two");
    }

    #[test]
    fn list_frontmatter_supports_inline_and_block_forms() {
        assert_eq!(
            front_list("sources: [a.md, b.md]", "sources"),
            vec!["a.md".to_owned(), "b.md".to_owned()]
        );
        assert_eq!(
            front_list("sources:\n  - a.md\n  - b.md", "sources"),
            vec!["a.md".to_owned(), "b.md".to_owned()]
        );
    }

    #[test]
    fn ignores_prose_glued_to_paths() {
        // Observed in the corpus: full-width punctuation concatenated onto a path.
        assert!(extract_file_refs("见 ~/.claude/skills/；DSH 配置").is_empty());
        assert!(extract_file_refs("~/.claude-profiles/）octopus.json").is_empty());
    }

    #[test]
    fn ignores_sed_style_patterns() {
        // `/\'.first/g` is a regex, not a file.
        assert!(extract_file_refs("用 sed '/.first/g' 替换").is_empty());
    }

    #[test]
    fn strips_line_number_suffixes() {
        let refs = extract_file_refs("见 /home/example-user/src/citrix.ts:45-54");
        assert_eq!(refs, vec!["/home/example-user/src/citrix.ts".to_owned()]);
    }

    #[test]
    fn keeps_real_document_paths() {
        let refs = extract_file_refs("读取 ~/.dsh/AGENTS.md 与 /home/example-user/notes/a.md。");
        assert!(
            refs.iter().any(|value| value.ends_with("AGENTS.md")),
            "{refs:?}"
        );
        assert!(
            refs.iter().any(|value| value.ends_with("notes/a.md")),
            "{refs:?}"
        );
    }

    #[test]
    fn splits_cjk_queries_into_bigrams() {
        let terms = query_terms("记忆策略");
        assert!(terms.contains(&"记忆".to_owned()));
        assert!(terms.contains(&"策略".to_owned()));
    }

    #[test]
    fn keeps_latin_tokens_whole() {
        let terms = query_terms("order-console 用法");
        assert!(terms.contains(&"order-console".to_owned()));
    }

    #[test]
    fn empty_query_has_no_terms() {
        assert!(query_terms("   ").is_empty());
    }

    #[test]
    fn skill_id_is_stable_per_name() {
        assert_eq!(skill_id_for("dsh", "a"), skill_id_for("dsh", "a"));
        assert_ne!(skill_id_for("dsh", "a"), skill_id_for("claude", "a"));
        assert_ne!(skill_id_for("dsh", "a"), skill_id_for("dsh", "b"));
    }
}
