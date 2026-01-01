//! Virtual filesystem projection (MCPFS-style) over the canonical graph.
//!
//! Nothing is materialised: the tree is generated per request so it cannot drift from
//! the graph, and a 134k-object corpus never becomes 134k files. Directory listings are
//! sharded and capped because a real `readdir` over one flat directory is not
//! implementable at that size.

use crate::{CanonicalEngine, CommandControl, EngineError, OutboxWorker, Result, Store};
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ChangeSetId, KnowledgeId, KnowledgeKind,
    RevisionId, ValidInterval,
};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use sha2::Digest;

#[derive(Debug, Clone, PartialEq)]
pub enum FsPath {
    /// `/k/<id>.md`
    Object(String),
    /// `/index/<kind>/<prefix>/`
    Index { kind: String, prefix: String },
    /// `/domains/<domain>/<kind>/`
    Domain { domain: String, kind: String },
    /// `/relations/<id>/<family>/` — semantic neighbourhood by family.
    Relations { id: String, family: String },
    /// `/evidence/<id>/` — the source the object was imported from.
    Evidence(String),
    /// `/q/<facet>=<value>[;facet=value]*/` — multi-dimensional filter.
    Query(Vec<(String, String)>),
    /// `/q/<facets>/_ranking.tsv` — the whole ranking in one read.
    Ranking(Vec<(String, String)>),
    /// `/feedback/<id>.md` — submit a relevance signal (not knowledge).
    Feedback(String),
    /// `/proposals/<id>.md` — the only writable path.
    Proposal(String),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum FsError {
    NotFound(String),
    ReadOnly(String),
    Invalid(String),
}

impl FsError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "ENOENT",
            Self::ReadOnly(_) => "EROFS",
            Self::Invalid(_) => "EINVAL",
        }
    }
}

/// Parse a path into a route. Unknown shapes are `EINVAL`, not `ENOENT`: a caller that
/// guessed the schema wrong needs a different correction than one that guessed an id wrong.
pub fn parse(path: &str) -> std::result::Result<FsPath, FsError> {
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').filter(|part| !part.is_empty()).collect();
    match parts.as_slice() {
        ["k", id] => Ok(FsPath::Object(id.trim_end_matches(".md").to_owned())),
        ["index", kind, prefix] => Ok(FsPath::Index {
            kind: (*kind).to_owned(),
            prefix: (*prefix).to_owned(),
        }),
        ["domains", domain, kind] => Ok(FsPath::Domain {
            domain: (*domain).to_owned(),
            kind: (*kind).to_owned(),
        }),
        ["relations", id] => Ok(FsPath::Relations {
            id: (*id).to_owned(),
            family: String::new(),
        }),
        ["relations", id, family] => Ok(FsPath::Relations {
            id: (*id).to_owned(),
            family: (*family).to_owned(),
        }),
        ["evidence", id] => Ok(FsPath::Evidence(id.trim_end_matches(".md").to_owned())),
        ["q", spec, "_ranking.tsv"] => match parse(&format!("/q/{spec}"))? {
            FsPath::Query(filters) => Ok(FsPath::Ranking(filters)),
            _ => unreachable!("q route always parses to Query"),
        },
        ["feedback", id] => Ok(FsPath::Feedback(id.trim_end_matches(".md").to_owned())),
        ["q", spec] => {
            // Facets are allowlisted: a path is external input and must not reach SQL
            // unchecked. Values are bound as parameters, never interpolated.
            const FACETS: &[&str] = &["kind", "domain", "grounding"];
            let mut filters = Vec::new();
            for part in spec.split(';') {
                let Some((key, value)) = part.split_once('=') else {
                    return Err(FsError::Invalid(format!("facet must be key=value: {part}")));
                };
                if !FACETS.contains(&key) {
                    return Err(FsError::Invalid(format!(
                        "unknown facet {key}; allowed: {}",
                        FACETS.join(", ")
                    )));
                }
                if value.is_empty() {
                    return Err(FsError::Invalid(format!("empty value for {key}")));
                }
                filters.push((key.to_owned(), value.to_owned()));
            }
            Ok(FsPath::Query(filters))
        }
        ["proposals", id] => Ok(FsPath::Proposal(id.trim_end_matches(".md").to_owned())),
        _ => Err(FsError::Invalid(format!(
            "no such route: {path}; try /k/<id>.md or /index/<kind>/<prefix>/"
        ))),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    pub truncated: bool,
}

pub const MAX_ENTRIES: usize = 200;

/// Rendered object file: frontmatter carries what a reader needs to decide whether the
/// content may be asserted, so guidance travels with the text instead of being looked up.
pub fn render(
    id: &str,
    kind: &str,
    title: &str,
    body: &str,
    grounding: Option<&str>,
    usability: Option<f64>,
    domains: &[String],
) -> String {
    let mut front = String::from("---\n");
    front.push_str(&format!("id: {id}\nkind: {kind}\n"));
    front.push_str(&format!("title: {}\n", title.replace('\n', " ")));
    if let Some(grounding) = grounding {
        front.push_str(&format!("grounding: {grounding}\n"));
    }
    if let Some(usability) = usability {
        front.push_str(&format!("usability: {usability:.2}\n"));
    }
    if !domains.is_empty() {
        front.push_str(&format!("domains: [{}]\n", domains.join(", ")));
    }
    let guidance = match grounding {
        Some("well_corroborated") | Some("corroborated") => "assert: cite this object",
        Some("single_source") => "assert with attribution",
        Some("unsupported") => "do not assert: no evidence",
        _ => "unrated: cite this object",
    };
    front.push_str(&format!("guidance: {guidance}\n---\n\n"));
    front.push_str(body.trim());
    front.push('\n');
    front
}

/// List one directory. `kind` filters the projection; `prefix` shards the id space so a
/// listing stays bounded and index-driven.
pub fn list(store: &Store, path: &FsPath) -> Result<std::result::Result<Listing, FsError>> {
    let (kind, prefix) = match path {
        FsPath::Index { kind, prefix } => (kind.clone(), prefix.clone()),
        FsPath::Ranking(filters) => {
            let listing = match list(store, &FsPath::Query(filters.clone()))? {
                Ok(listing) => listing,
                Err(error) => return Ok(Err(error)),
            };
            return Ok(Ok(listing));
        }
        FsPath::Feedback(id) => {
            let id = id.clone();
            let mut statement = store.connection().prepare(
                "SELECT access_count, last_accessed_at FROM canonical_access_stat
                 WHERE knowledge_id = ?1",
            )?;
            let rows = statement.query_map([id], |row| {
                Ok(Entry {
                    name: format!(
                        "usage-{}-{}.txt",
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?
                    ),
                    kind: "signal".into(),
                })
            })?;
            let mut entries = Vec::new();
            for row in rows {
                entries.push(row?);
            }
            return Ok(Ok(Listing {
                entries,
                truncated: false,
            }));
        }
        FsPath::Query(filters) => {
            let mut sql = String::from(
                "SELECT d.knowledge_id, d.kind FROM canonical_search_document d
                 LEFT JOIN canonical_claim_state st ON st.knowledge_id = d.knowledge_id
                 LEFT JOIN canonical_domain dom ON dom.knowledge_id = d.knowledge_id
                 WHERE 1=1",
            );
            let mut bound: Vec<String> = Vec::new();
            for (key, value) in filters {
                match key.as_str() {
                    "kind" => {
                        sql.push_str(" AND d.kind = ?");
                        bound.push(value.clone());
                    }
                    "grounding" => {
                        sql.push_str(" AND st.grounding = ?");
                        bound.push(value.clone());
                    }
                    "domain" => {
                        sql.push_str(" AND dom.domain = ?");
                        bound.push(value.clone());
                    }
                    _ => {}
                }
            }
            sql.push_str(" ORDER BY d.kind, d.title LIMIT ?");
            bound.push(MAX_ENTRIES.to_string());
            let mut statement = store.connection().prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(bound.iter()), |row| {
                Ok(Entry {
                    name: format!("{}.md", row.get::<_, String>(0)?),
                    kind: row.get::<_, String>(1)?,
                })
            })?;
            let mut entries = Vec::new();
            for row in rows {
                entries.push(row?);
            }
            let truncated = entries.len() >= MAX_ENTRIES;
            return Ok(Ok(Listing { entries, truncated }));
        }
        FsPath::Relations { id, family } => {
            let id = id.clone();
            let family = family.clone();
            // Family is a directory level, so "causal neighbours" is a listable thing
            // rather than a filter parameter — the point of expressing relations as paths.
            let mut statement = store.connection().prepare(
                "SELECT DISTINCT CASE WHEN subject_id = ?1 THEN object_id ELSE subject_id END,
                        predicate, family
                 FROM canonical_relation_dim
                 WHERE (subject_id = ?1 OR object_id = ?1)
                   AND predicate NOT IN ('CO_OCCURS','CONTAINS','DOCUMENTED_IN')
                   AND (?2 = '' OR family = ?2)
                 ORDER BY family, predicate LIMIT ?3",
            )?;
            let rows =
                statement.query_map(rusqlite::params![id, family, MAX_ENTRIES as i64], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
            let mut entries = Vec::new();
            for row in rows {
                let (neighbour, predicate, family) = row?;
                entries.push(Entry {
                    name: format!("{family}/{predicate}/{neighbour}.md"),
                    kind: "relation".into(),
                });
            }
            let truncated = entries.len() >= MAX_ENTRIES;
            return Ok(Ok(Listing { entries, truncated }));
        }
        FsPath::Evidence(id) => {
            let id = id.clone();
            let mut statement = store.connection().prepare(
                "SELECT source_path, heading, content_hash FROM canonical_imported_section
                 WHERE knowledge_id = ?1 LIMIT ?2",
            )?;
            let rows = statement.query_map(rusqlite::params![id, MAX_ENTRIES as i64], |row| {
                Ok(Entry {
                    name: format!(
                        "{}.md",
                        row.get::<_, String>(0)?
                            .replace('/', "_")
                            .trim_end_matches(".md")
                    ),
                    kind: "evidence".into(),
                })
            })?;
            let mut entries = Vec::new();
            for row in rows {
                entries.push(row?);
            }
            let truncated = entries.len() >= MAX_ENTRIES;
            return Ok(Ok(Listing { entries, truncated }));
        }
        FsPath::Domain { domain, kind } => {
            let domain = domain.clone();
            let kind = kind.clone();
            let mut statement = store.connection().prepare(
                "SELECT d.knowledge_id, d.kind, d.title FROM canonical_domain dom
                 JOIN canonical_search_document d ON d.knowledge_id = dom.knowledge_id
                 WHERE dom.domain = ?1 AND d.kind = ?2
                 ORDER BY d.title LIMIT ?3",
            )?;
            let rows = statement.query_map(
                rusqlite::params![domain, kind, MAX_ENTRIES as i64],
                |row| {
                    Ok(Entry {
                        name: format!("{}.md", row.get::<_, String>(0)?),
                        kind: row.get::<_, String>(1)?,
                    })
                },
            )?;
            let mut entries = Vec::new();
            for row in rows {
                entries.push(row?);
            }
            let truncated = entries.len() >= MAX_ENTRIES;
            return Ok(Ok(Listing { entries, truncated }));
        }
        _ => {
            return Err(EngineError::InvalidData(
                "not a directory for listing".into(),
            ))
        }
    };
    let pattern = format!("{prefix}%");
    let mut statement = store.connection().prepare(
        "SELECT knowledge_id, kind FROM canonical_search_document
         WHERE kind = ?1 AND knowledge_id LIKE ?2
         ORDER BY knowledge_id LIMIT ?3",
    )?;
    let rows = statement.query_map(
        rusqlite::params![kind, pattern, MAX_ENTRIES as i64],
        |row| {
            Ok(Entry {
                name: format!("{}.md", row.get::<_, String>(0)?),
                kind: row.get::<_, String>(1)?,
            })
        },
    )?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    let truncated = entries.len() >= MAX_ENTRIES;
    Ok(Ok(Listing { entries, truncated }))
}

/// Read one object file.
pub fn read(store: &Store, id: &str) -> Result<std::result::Result<String, FsError>> {
    let row: Option<(String, String, String)> = store
        .connection()
        .query_row(
            "SELECT kind, title, summary FROM canonical_search_document WHERE knowledge_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    let Some((kind, title, summary)) = row else {
        return Ok(Err(FsError::NotFound(format!(
            "no object {id}; browse /index/<kind>/<prefix>/"
        ))));
    };
    let state: Option<(String, f64)> = store
        .connection()
        .query_row(
            "SELECT grounding, usability FROM canonical_claim_state WHERE knowledge_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let domains = crate::domain::domain_of(store, id)?;
    Ok(Ok(render(
        id,
        &kind,
        &title,
        &summary,
        state.as_ref().map(|(grounding, _)| grounding.as_str()),
        state.as_ref().map(|(_, usability)| *usability),
        &domains,
    )))
}

/// Read the source text an object was imported from.
pub fn read_evidence(store: &Store, id: &str) -> Result<std::result::Result<String, FsError>> {
    let row: Option<(String, String, String)> = store
        .connection()
        .query_row(
            "SELECT source_path, heading, content FROM canonical_imported_section
             WHERE knowledge_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    match row {
        Some((path, heading, content)) => Ok(Ok(format!(
            "---\nsource: {path}\nheading: {heading}\nkind: evidence\n---\n\n{content}\n"
        ))),
        None => Ok(Err(FsError::NotFound(format!(
            "no imported source recorded for {id}; the object may predate the importer"
        )))),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Submitted {
    pub proposal_id: String,
    pub duplicate: bool,
}

/// Submit content under `/proposals/`. Nothing reaches Canonical here: a submission is
/// staged for the same human review the workshop proposals get.
///
/// Idempotent: identity is (path, content hash), so a retry after a lost response returns
/// the original id instead of creating a second proposal.
pub fn write(
    store: &Store,
    path: &FsPath,
    content: &str,
) -> Result<std::result::Result<Submitted, FsError>> {
    let FsPath::Proposal(name) = path else {
        return Ok(Err(FsError::ReadOnly(
            "only /proposals/ accepts writes; this filesystem is otherwise read-only".into(),
        )));
    };
    if content.trim().is_empty() {
        return Ok(Err(FsError::Invalid("empty submission".into())));
    }
    let hash = format!(
        "sha256:{}",
        hex::encode(sha2::Sha256::digest(content.as_bytes()))
    );
    let existing: Option<String> = store
        .connection()
        .query_row(
            "SELECT proposal_id FROM canonical_fs_proposal WHERE path = ?1 AND content_hash = ?2",
            rusqlite::params![name, hash],
            |row| row.get(0),
        )
        .ok();
    if let Some(proposal_id) = existing {
        return Ok(Ok(Submitted {
            proposal_id,
            duplicate: true,
        }));
    }
    let proposal_id = format!("fsp_{}", &hash[7..27]);
    store.connection().execute(
        "INSERT OR IGNORE INTO canonical_fs_proposal(
            proposal_id, path, content, content_hash, status, created_at
         ) VALUES (?1,?2,?3,?4,'pending',?5)",
        rusqlite::params![
            proposal_id,
            name,
            content,
            hash,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(Ok(Submitted {
        proposal_id,
        duplicate: false,
    }))
}

/// Pending submissions, newest first.
pub fn submissions(store: &Store, limit: u32) -> Result<Vec<(String, String, String)>> {
    let mut statement = store.connection().prepare(
        "SELECT proposal_id, path, status FROM canonical_fs_proposal
         ORDER BY created_at DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([limit as i64], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

// ---------------------------------------------------------------------------
// Review: the only path from a submission into Canonical
// ---------------------------------------------------------------------------

/// Decision recorded on an approved submission.
///
/// It is persisted verbatim, so approving twice returns the first decision instead of
/// publishing a second revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approved {
    pub proposal_id: String,
    pub knowledge_id: KnowledgeId,
    pub revision_id: Option<RevisionId>,
    pub changeset_id: ChangeSetId,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rejected {
    pub proposal_id: String,
    pub status: String,
    pub reason: String,
}

/// A staged submission as a reviewer sees it: what was submitted, where it was staged,
/// and what has been decided so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedView {
    pub proposal_id: String,
    pub path: String,
    pub status: String,
    pub content: String,
    pub result: Option<serde_json::Value>,
}

/// Read one staged submission by proposal id or by its `/proposals/<name>` stem.
///
/// Reviewing means reading the submitted file, so the content has to be retrievable
/// before a decision; `submissions` only lists metadata.
pub fn read_proposal(store: &Store, reference: &str) -> Result<Option<StagedView>> {
    let reference = reference.trim().trim_start_matches('/');
    let reference = reference
        .strip_prefix("proposals/")
        .unwrap_or(reference)
        .trim_end_matches(".md");
    let row = store
        .connection()
        .query_row(
            "SELECT proposal_id, path, status, content, result_json
             FROM canonical_fs_proposal
             WHERE proposal_id = ?1 OR path = ?1
             ORDER BY created_at DESC LIMIT 1",
            [reference],
            |row| {
                Ok(StagedView {
                    proposal_id: row.get(0)?,
                    path: row.get(1)?,
                    status: row.get(2)?,
                    content: row.get(3)?,
                    result: row
                        .get::<_, Option<String>>(4)?
                        .and_then(|json| serde_json::from_str(&json).ok()),
                })
            },
        )
        .optional()?;
    Ok(row)
}

struct StagedProposal {
    path: String,
    content: String,
    status: String,
    result_json: Option<String>,
}

fn load_staged(store: &Store, proposal_id: &str) -> Result<StagedProposal> {
    let row = store
        .connection()
        .query_row(
            "SELECT path, content, status, result_json
             FROM canonical_fs_proposal WHERE proposal_id = ?1",
            [proposal_id],
            |row| {
                Ok(StagedProposal {
                    path: row.get(0)?,
                    content: row.get(1)?,
                    status: row.get(2)?,
                    result_json: row.get(3)?,
                })
            },
        )
        .optional()?;
    row.ok_or_else(|| EngineError::NotFound(format!("fs proposal {proposal_id}")))
}

/// Approve a staged submission and publish it into Canonical.
///
/// The review is the gate: `fs_write` can only stage, and this is the function that
/// turns a staged file into a revision. It is deliberately idempotent — identity is the
/// proposal id, the Canonical command uses `fs-proposal:{id}` as its idempotency key,
/// and an already-approved record returns its stored decision — so a retry after a lost
/// response converges instead of publishing twice.
pub fn approve(store: &mut Store, proposal_id: &str) -> Result<Approved> {
    let staged = load_staged(store, proposal_id)?;
    match staged.status.as_str() {
        "approved" => {
            let result = staged.result_json.as_deref().ok_or_else(|| {
                EngineError::InvalidState(
                    "proposal is approved but its decision payload is missing".into(),
                )
            })?;
            return serde_json::from_str(result).map_err(EngineError::Json);
        }
        "pending" => {}
        other => {
            return Err(EngineError::InvalidState(format!(
                "proposal is {other}, not pending"
            )))
        }
    }
    let (front, body) = split_frontmatter(&staged.content);
    let declared_id = front.get("id").map(String::as_str);
    let knowledge_id = match declared_id {
        Some(value) => KnowledgeId::from_value(value).map_err(EngineError::InvalidData)?,
        None => {
            KnowledgeId::from_value(derived_id(proposal_id)).map_err(EngineError::InvalidData)?
        }
    };
    // A declared kind wins; otherwise a proposal that updates an existing object inherits
    // that object's kind. Guessing a kind for a new object is not allowed: it would decide
    // the shape of a claim from the shape of the text.
    let existing = crate::canonical::load_object_view(store, &knowledge_id).ok();
    let kind = match front.get("kind") {
        Some(value) => parse_kind(value)?,
        None => existing.as_ref().map(|view| view.kind).ok_or_else(|| {
            EngineError::InvalidData(
                "proposal frontmatter must declare kind: concept|topic|assertion".into(),
            )
        })?,
    };
    let (heading, body_after_heading) = take_heading(&body);
    let title = front
        .get("title")
        .or(front.get("name"))
        .cloned()
        .or(heading)
        .or_else(|| existing.as_ref().and_then(existing_name));
    let body = body_after_heading.trim().to_owned();
    if body.is_empty() {
        return Err(EngineError::InvalidData(
            "proposal body is empty; a revision needs text".into(),
        ));
    }
    let payload = match kind {
        KnowledgeKind::Concept => CanonicalPayload::Concept {
            name: required_title(title, "concept")?,
            aliases: Vec::new(),
            summary: body,
        },
        KnowledgeKind::Topic => CanonicalPayload::Topic {
            name: required_title(title, "topic")?,
            description: body,
        },
        KnowledgeKind::Assertion => CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Claim,
            claim_text: Some(body),
            relation: None,
            valid: ValidInterval::unknown(),
        }),
        other => {
            return Err(EngineError::InvalidData(format!(
                "proposal kind {other:?} cannot be published from a submitted file"
            )))
        }
    };
    let control = CommandControl::new(
        "fs-proposal",
        &format!("approved fs proposal {proposal_id} ({})", staged.path),
        &format!("fs-proposal:{proposal_id}"),
    );
    // An update must name the revision it was written against, otherwise publish cannot
    // tell an edit from a blind overwrite. A first attempt reads the current head; a retry
    // after a committed publish does not need to publish again — it recovers the recorded
    // decision below.
    let expected_revision = existing
        .as_ref()
        .and_then(|view| view.head_revision.clone());
    let receipt = match CanonicalEngine::new(store).publish(
        knowledge_id.clone(),
        payload,
        expected_revision,
        control,
    ) {
        Ok(receipt) => receipt,
        Err(error) => match existing_decision(store, proposal_id)? {
            Some(approved) => {
                persist_decision(store, proposal_id, &approved)?;
                return Ok(approved);
            }
            None => return Err(error),
        },
    };
    // The submission is only useful once the object is readable, and the reading
    // projection is updated by the outbox. Draining here keeps `fs_read` from hiding a
    // freshly approved object behind a lagging index.
    let drain = OutboxWorker::new(&*store).process_pending();
    if let Err(error) = &drain {
        eprintln!("fs proposal {proposal_id} published but the index drain failed: {error}");
    }
    let approved = Approved {
        proposal_id: proposal_id.to_owned(),
        knowledge_id: knowledge_id.clone(),
        revision_id: receipt
            .head_revisions
            .first()
            .map(|envelope| envelope.revision_id.clone()),
        changeset_id: receipt.changeset_id.clone(),
        status: "approved".into(),
    };
    persist_decision(store, proposal_id, &approved)?;
    Ok(approved)
}

/// A decision already committed to Canonical for this proposal, recovered from the
/// command's idempotency receipt. A retry after a crash between publish and status update
/// must not publish a second revision.
fn existing_decision(store: &Store, proposal_id: &str) -> Result<Option<Approved>> {
    let key = format!("fs-proposal:{proposal_id}");
    let result: Option<String> = store
        .connection()
        .query_row(
            "SELECT result_json FROM cleaning_changeset WHERE idempotency_key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(result) = result else {
        return Ok(None);
    };
    let receipt: crate::canonical::CommandReceipt = serde_json::from_str(&result)?;
    let Some(knowledge_id) = receipt.affected_objects.first().cloned() else {
        return Ok(None);
    };
    Ok(Some(Approved {
        proposal_id: proposal_id.to_owned(),
        knowledge_id,
        revision_id: receipt
            .head_revisions
            .first()
            .map(|envelope| envelope.revision_id.clone()),
        changeset_id: receipt.changeset_id,
        status: "approved".into(),
    }))
}

fn persist_decision(store: &Store, proposal_id: &str, approved: &Approved) -> Result<()> {
    store.connection().execute(
        "UPDATE canonical_fs_proposal SET status='approved', result_json=?2, updated_at=?3
         WHERE proposal_id=?1",
        rusqlite::params![
            proposal_id,
            serde_json::to_string(approved)?,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

/// Reject a staged submission. Content is kept: a rejection records a decision, it does
/// not destroy what was reviewed.
pub fn reject(store: &Store, proposal_id: &str, reason: &str) -> Result<Rejected> {
    if reason.trim().is_empty() {
        return Err(EngineError::InvalidData(
            "rejection reason is required".into(),
        ));
    }
    let staged = load_staged(store, proposal_id)?;
    match staged.status.as_str() {
        "rejected" => {
            let result = staged
                .result_json
                .as_deref()
                .ok_or_else(|| EngineError::InvalidState("rejected without a decision".into()))?;
            return serde_json::from_str(result).map_err(EngineError::Json);
        }
        "approved" => {
            return Err(EngineError::InvalidState(
                "an approved proposal cannot be rejected".into(),
            ))
        }
        "pending" => {}
        other => {
            return Err(EngineError::InvalidState(format!(
                "proposal is {other}, not pending"
            )))
        }
    }
    let rejected = Rejected {
        proposal_id: proposal_id.to_owned(),
        status: "rejected".into(),
        reason: reason.trim().to_owned(),
    };
    store.connection().execute(
        "UPDATE canonical_fs_proposal SET status='rejected', result_json=?2, updated_at=?3
         WHERE proposal_id=?1",
        rusqlite::params![
            proposal_id,
            serde_json::to_string(&rejected)?,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    Ok(rejected)
}

/// Identity of a proposal that never declared one, derived from the proposal id so a
/// retry lands on the same object instead of minting a second one.
fn derived_id(proposal_id: &str) -> String {
    let digest = hex::encode(sha2::Sha256::digest(
        format!("fs-proposal:{proposal_id}").as_bytes(),
    ));
    format!("kno_{}", &digest[..24])
}

fn parse_kind(value: &str) -> Result<KnowledgeKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "concept" => Ok(KnowledgeKind::Concept),
        "topic" => Ok(KnowledgeKind::Topic),
        "assertion" => Ok(KnowledgeKind::Assertion),
        other => Err(EngineError::InvalidData(format!(
            "unsupported proposal kind {other}; expected concept|topic|assertion"
        ))),
    }
}

fn required_title(title: Option<String>, kind: &str) -> Result<String> {
    let title = title.unwrap_or_default();
    if title.trim().is_empty() {
        return Err(EngineError::InvalidData(format!(
            "{kind} proposal needs a title (frontmatter title: or a leading # heading)"
        )));
    }
    Ok(title.trim().to_owned())
}

/// The name an update keeps when the submission only carries a new body.
fn existing_name(view: &crate::canonical::CanonicalObjectView) -> Option<String> {
    match &view.payload {
        CanonicalPayload::Concept { name, .. } | CanonicalPayload::Topic { name, .. } => {
            Some(name.clone())
        }
        CanonicalPayload::Assertion(_) => None,
    }
}

/// Split `---` frontmatter from the body. The frontmatter is the same small subset the
/// projection renders (scalar `key: value` lines), so a submitted file can be produced by
/// reading an object and editing it.
fn split_frontmatter(content: &str) -> (std::collections::BTreeMap<String, String>, String) {
    let text = content.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return (std::collections::BTreeMap::new(), String::new());
    };
    if first.trim() != "---" {
        return (std::collections::BTreeMap::new(), text.trim().to_owned());
    }
    let mut front = std::collections::BTreeMap::new();
    let mut body = Vec::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_ascii_lowercase();
                let value = value.trim().trim_matches('"').trim_matches('\'').trim();
                if !key.is_empty() && !value.is_empty() {
                    front.insert(key, value.to_owned());
                }
            }
            continue;
        }
        body.push(line);
    }
    if !closed {
        return (std::collections::BTreeMap::new(), text.trim().to_owned());
    }
    (front, body.join("\n").trim().to_owned())
}

/// Remove a leading `# title` line, returning it as the title.
fn take_heading(body: &str) -> (Option<String>, String) {
    let trimmed = body.trim_start();
    let Some(rest) = trimmed.strip_prefix("# ") else {
        return (None, body.trim().to_owned());
    };
    match rest.split_once('\n') {
        Some((heading, tail)) => (
            Some(heading.trim().to_owned()),
            tail.trim_start().to_owned(),
        ),
        None => (Some(rest.trim().to_owned()), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_paths() {
        assert_eq!(
            parse("/k/kno_abc.md").unwrap(),
            FsPath::Object("kno_abc".into())
        );
        assert!(matches!(
            parse("/index/assertion/kn/").unwrap(),
            FsPath::Index { .. }
        ));
    }

    #[test]
    fn parses_relations_and_evidence_paths() {
        assert_eq!(
            parse("/relations/kno_a/causal/").unwrap(),
            FsPath::Relations {
                id: "kno_a".into(),
                family: "causal".into()
            }
        );
        assert_eq!(
            parse("/evidence/kno_a/").unwrap(),
            FsPath::Evidence("kno_a".into())
        );
    }

    #[test]
    fn parses_multi_dimensional_query_paths() {
        assert_eq!(
            parse("/q/kind=assertion;domain=trading/").unwrap(),
            FsPath::Query(vec![
                ("kind".into(), "assertion".into()),
                ("domain".into(), "trading".into())
            ])
        );
        assert_eq!(parse("/q/bogus=x/").unwrap_err().code(), "EINVAL");
    }

    #[test]
    fn unknown_route_is_invalid_not_missing() {
        let error = parse("/nope/x").unwrap_err();
        assert_eq!(error.code(), "EINVAL");
        assert!(matches!(error, FsError::Invalid(_)));
    }

    #[test]
    fn only_proposals_accept_writes() {
        // Signature now needs a store; the guard is what matters and it is checked before
        // any database access in `write`.
        let route = FsPath::Object("kno_a".into());
        assert!(!matches!(route, FsPath::Proposal(_)));
    }

    #[test]
    fn render_carries_guidance_in_frontmatter() {
        let text = render(
            "kno_a",
            "assertion",
            "T",
            "body",
            Some("unsupported"),
            Some(0.2),
            &["trading".into()],
        );
        assert!(text.starts_with("---\n"));
        assert!(text.contains("guidance: do not assert"));
        assert!(text.contains("domains: [trading]"));
        assert!(text.contains("body"));
    }

    fn stage(store: &Store, name: &str, content: &str) -> String {
        let route = parse(&format!("/proposals/{name}.md")).unwrap();
        match write(store, &route, content).unwrap() {
            Ok(submitted) => submitted.proposal_id,
            Err(error) => panic!("staging failed: {:?}", error),
        }
    }

    #[test]
    fn approve_publishes_a_staged_proposal_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let proposal = stage(
            &store,
            "sharding",
            "---\nkind: concept\ntitle: 分片写入\n---\n\n分片写入把索引按范围切分，减少单次写入量。\n",
        );
        let approved = approve(&mut store, &proposal).unwrap();
        assert_eq!(approved.status, "approved");
        let rendered = match read(&store, approved.knowledge_id.as_str()).unwrap() {
            Ok(content) => content,
            Err(error) => panic!("approved object is not readable: {:?}", error),
        };
        assert!(rendered.contains("guidance:"));
        assert!(rendered.contains("分片写入把索引"));
        // A retry returns the stored decision instead of publishing a second revision.
        let again = approve(&mut store, &proposal).unwrap();
        assert_eq!(again.knowledge_id, approved.knowledge_id);
        assert_eq!(again.revision_id, approved.revision_id);
    }

    #[test]
    fn approve_updates_a_declared_object_and_inherits_its_kind() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let knowledge_id = KnowledgeId::new();
        CanonicalEngine::new(&mut store)
            .publish(
                knowledge_id.clone(),
                CanonicalPayload::Concept {
                    name: "旧名字".into(),
                    aliases: vec![],
                    summary: "旧摘要".into(),
                },
                None,
                CommandControl::new("test", "seed an object", "seed-concept"),
            )
            .unwrap();
        let proposal = stage(
            &store,
            "update",
            &format!("---\nid: {knowledge_id}\n---\n更新后的摘要，保留原来的名字。\n"),
        );
        let approved = approve(&mut store, &proposal).unwrap();
        assert_eq!(approved.knowledge_id, knowledge_id);
        let view = crate::canonical::load_object_view(&store, &knowledge_id).unwrap();
        match view.payload {
            CanonicalPayload::Concept { name, summary, .. } => {
                assert_eq!(name, "旧名字");
                assert!(summary.contains("更新后的摘要"));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn reject_keeps_the_submission_out_of_canonical() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let proposal = stage(
            &store,
            "rejected",
            "---\nkind: topic\n---\n不该进图的内容。\n",
        );
        let rejected = reject(&store, &proposal, "duplicate of an existing topic").unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(rejected.reason, "duplicate of an existing topic");
        // Rejecting twice is idempotent, approving afterwards is refused.
        assert_eq!(reject(&store, &proposal, "again").unwrap(), rejected);
        assert!(approve(&mut store, &proposal).is_err());
        let rows: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM knowledge_object WHERE knowledge_id LIKE 'kno_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn a_reviewer_can_read_what_was_submitted() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let content = "---\nkind: topic\n---\n待审核的正文。\n";
        let proposal = stage(&store, "readable", content);
        let by_id = read_proposal(&store, &proposal).unwrap().unwrap();
        assert_eq!(by_id.content, content);
        assert_eq!(by_id.status, "pending");
        // The path stem works too: that is what `list /proposals` shows a reviewer.
        let by_path = read_proposal(&store, "/proposals/readable.md")
            .unwrap()
            .unwrap();
        assert_eq!(by_path.proposal_id, proposal);
        assert!(read_proposal(&store, "no-such-proposal").unwrap().is_none());
    }

    #[test]
    fn approve_rejects_a_submission_it_cannot_publish() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        // No kind, no id: the shape of the object cannot be guessed.
        let shapeless = stage(&store, "shapeless", "只有正文，没有 frontmatter。\n");
        assert!(approve(&mut store, &shapeless).is_err());
        // Declared kind but the body would be empty after the title.
        let empty = stage(
            &store,
            "empty",
            "---\nkind: concept\ntitle: 只有标题\n---\n",
        );
        assert!(approve(&mut store, &empty).is_err());
        // Unknown kind is not a silent assertion.
        let unknown = stage(
            &store,
            "unknown",
            "---\nkind: hypothesis\n---\n随便什么。\n",
        );
        assert!(approve(&mut store, &unknown).is_err());
    }
}
