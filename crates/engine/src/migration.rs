//! Rollback-safe promotion from the raw legacy layer into Canonical knowledge.
//!
//! The source database is always read-only. Promotion uses stable IDs and content-bound
//! idempotency keys, while reconciliation independently checks source -> raw -> Canonical ->
//! evidence. Backup and restore use SQLite's online backup API rather than deleting revisions.

use crate::{
    canonical::object_row,
    legacy::{read_nodes, read_relation_families, IMPORTER},
    CanonicalEngine, CommandControl, CommandReceipt, EngineError, EvidenceService,
    RegisterEvidenceInput, Result, Store,
};
use chrono::Utc;
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, EvidenceId, KnowledgeId,
    ObjectLifecycle, ParticipantTarget, RelationPayload, RevisionId, RoleParticipant, SourceId,
    SourceRevisionId, ValidInterval,
};
use rusqlite::{backup::Backup, params, Connection, OpenFlags, OptionalExtension};

/// Bump when payload derivation changes so stale promotions are recomputed
/// instead of being trusted through their unchanged source hash.
const PAYLOAD_VERSION: &str = "2";
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionSummary {
    pub nodes_published: u64,
    pub relations_published: u64,
    pub unchanged: u64,
    pub evidence_linked: u64,
    pub quarantined: u64,
    pub filtered: u64,
    pub relations_quarantined: u64,
    pub backup: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciliationIssue {
    pub kind: String,
    pub external_id: String,
    pub knowledge_id: Option<KnowledgeId>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciliationReport {
    pub status: String,
    pub source_nodes: u64,
    pub source_relations: u64,
    pub promoted_nodes: u64,
    pub promoted_relations: u64,
    pub quarantined_relations: u64,
    pub issue_count: u64,
    pub source_fingerprint: String,
    pub issues: Vec<ReconciliationIssue>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackReport {
    pub restored_backup: String,
    pub pre_rollback_backup: String,
    pub status: String,
}

#[derive(Debug)]
struct RawItem {
    external_id: String,
    legacy_kind: String,
    raw: Value,
    content_hash: String,
}

#[derive(Debug)]
struct RawRelation {
    item: RawItem,
    src: Option<String>,
    dst: Option<String>,
    predicate: String,
    normalization_status: String,
}

#[derive(Debug)]
struct LegacyLink {
    knowledge_id: KnowledgeId,
    revision_id: RevisionId,
    source_content_hash: String,
    evidence_id: EvidenceId,
}

/// Promote all imported raw records after creating a consistent destination backup.
/// Streams raw rows in batches so large legacy imports do not exhaust memory.
pub fn promote_legacy(store: &mut Store) -> Result<PromotionSummary> {
    let backup = create_backup(store, "pre-promote")?;
    let stored_version: Option<String> = store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key='promotion_payload_version'",
            [],
            |row| row.get(0),
        )
        .ok();
    let force = stored_version.as_deref() != Some(PAYLOAD_VERSION);
    let mut summary = PromotionSummary {
        nodes_published: 0,
        relations_published: 0,
        unchanged: 0,
        evidence_linked: 0,
        quarantined: 0,
        filtered: 0,
        relations_quarantined: 0,
        backup: backup.to_string_lossy().into_owned(),
    };

    let mut offset = 0_i64;
    loop {
        let nodes = read_raw_nodes_batch(store, offset, 200)?;
        if nodes.is_empty() {
            break;
        }
        let count = nodes.len() as i64;
        for node in &nodes {
            if !is_promotable(node) {
                summary.filtered += 1;
                continue;
            }
            if promote_node(store, node, force, &mut summary)? {
                summary.nodes_published += 1;
            } else {
                summary.unchanged += 1;
            }
        }
        offset += count;
        if count < 200 {
            break;
        }
    }

    let mut offset = 0_i64;
    loop {
        let relations = read_raw_relations_batch(store, offset, 200)?;
        if relations.is_empty() {
            break;
        }
        let count = relations.len() as i64;
        for relation in &relations {
            if relation.normalization_status == "quarantine" {
                summary.quarantined += 1;
                continue;
            }
            if promote_relation(store, relation, force, &mut summary)? {
                summary.relations_published += 1;
            } else {
                summary.unchanged += 1;
            }
        }
        offset += count;
        if count < 200 {
            break;
        }
    }
    store.connection().execute(
        "INSERT INTO canonical_search_meta(key,value) VALUES ('promotion_payload_version',?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [PAYLOAD_VERSION],
    )?;
    Ok(summary)
}

/// Compare a live legacy source with the independently stored raw and Canonical layers.
pub fn reconcile_legacy(store: &Store, source: impl AsRef<Path>) -> Result<ReconciliationReport> {
    let source = source.as_ref();
    if fs::canonicalize(source)? == fs::canonicalize(store.db_path())? {
        return Err(EngineError::InvalidData(
            "legacy source and destination must differ".into(),
        ));
    }
    let connection = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA query_only = ON;")?;
    let nodes = read_nodes(&connection)?;
    let relations = read_relation_families(&connection)?;
    drop(connection);

    let node_ids: HashSet<String> = nodes
        .iter()
        .map(|node| node.raw["id"].as_str().unwrap_or_default().to_owned())
        .collect();
    let mut issues = Vec::new();
    let mut fingerprints = Vec::new();
    for node in &nodes {
        let raw_json = serde_json::to_string(&node.raw)?;
        let hash = ContentHash::from_bytes(raw_json.as_bytes());
        fingerprints.push((node.external_id.clone(), hash.as_str().to_owned()));
        let knowledge_id = stable_knowledge_id("node", &node.external_id)?;
        inspect_item(
            store,
            "node",
            &node.external_id,
            &raw_json,
            hash.as_str(),
            &knowledge_id,
            &mut issues,
        )?;
    }
    let mut quarantined = 0;
    for relation in &relations {
        let src_valid = relation
            .src
            .as_ref()
            .is_some_and(|id| node_ids.contains(id));
        let dst_literal = relation.raw["dst_is_literal"].as_i64().unwrap_or(0) == 1;
        let dst_valid = dst_literal
            || relation
                .dst
                .as_ref()
                .is_some_and(|id| node_ids.contains(id));
        let raw_json = serde_json::to_string(&relation.raw)?;
        let hash = ContentHash::from_bytes(raw_json.as_bytes());
        fingerprints.push((relation.external_id.clone(), hash.as_str().to_owned()));
        if !(src_valid && dst_valid) {
            quarantined += 1;
            continue;
        }
        let knowledge_id = stable_knowledge_id("relation", &relation.external_id)?;
        inspect_item(
            store,
            "relation",
            &relation.external_id,
            &raw_json,
            hash.as_str(),
            &knowledge_id,
            &mut issues,
        )?;
        if let Some(subject) = &relation.src {
            inspect_participant(
                store,
                &knowledge_id,
                &relation.external_id,
                "subject",
                Some(&stable_knowledge_id("node", &format!("knodes:{subject}"))?),
                None,
                &mut issues,
            )?;
        }
        if let Some(object) = &relation.dst {
            if dst_literal {
                inspect_participant(
                    store,
                    &knowledge_id,
                    &relation.external_id,
                    "object",
                    None,
                    Some(object),
                    &mut issues,
                )?;
            } else {
                inspect_participant(
                    store,
                    &knowledge_id,
                    &relation.external_id,
                    "object",
                    Some(&stable_knowledge_id("node", &format!("knodes:{object}"))?),
                    None,
                    &mut issues,
                )?;
            }
        }
    }
    let issue_count = issues.len() as u64;
    issues.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.external_id.cmp(&right.external_id))
    });
    let truncated = issues.len() > 100;
    issues.truncate(100);
    let source_fingerprint = ContentHash::from_bytes(&serde_json::to_vec(&fingerprints)?);
    Ok(ReconciliationReport {
        status: if issue_count == 0 {
            "matched".into()
        } else {
            "attention_required".into()
        },
        source_nodes: nodes.len() as u64,
        source_relations: relations.len() as u64,
        promoted_nodes: count_links(store, "node")?,
        promoted_relations: count_links(store, "relation")?,
        quarantined_relations: quarantined,
        issue_count,
        source_fingerprint: source_fingerprint.as_str().to_owned(),
        issues,
        truncated,
    })
}

/// Restore a destination database from a migration backup after explicit confirmation.
/// A fresh backup of the current state is created first so rollback itself is recoverable.
pub fn rollback_legacy(
    store: &mut Store,
    backup_path: impl AsRef<Path>,
    confirmed: bool,
) -> Result<RollbackReport> {
    if !confirmed {
        return Err(EngineError::InvalidData(
            "rollback requires confirmed=true; stop the HTTP/MCP writers first".into(),
        ));
    }
    let backup_path = backup_path.as_ref();
    let source_canonical = fs::canonicalize(backup_path)?;
    if source_canonical == fs::canonicalize(store.db_path())? {
        return Err(EngineError::InvalidData(
            "rollback backup and destination must differ".into(),
        ));
    }
    let source = Connection::open_with_flags(backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity: String = source.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(EngineError::InvalidData(
            "rollback backup failed SQLite integrity_check".into(),
        ));
    }
    let pre_rollback = create_backup(store, "pre-rollback")?;
    let backup = Backup::new(&source, store.connection_mut())?;
    backup.step(-1)?;
    drop(backup);
    drop(source);
    Ok(RollbackReport {
        restored_backup: source_canonical.to_string_lossy().into_owned(),
        pre_rollback_backup: pre_rollback.to_string_lossy().into_owned(),
        status: "restored".into(),
    })
}

fn create_backup(store: &Store, label: &str) -> Result<PathBuf> {
    let directory = store.root().join("migrations");
    fs::create_dir_all(&directory)?;
    let path = directory.join(format!(
        "{label}-{}.db",
        Utc::now().format("%Y%m%dT%H%M%S%.6fZ")
    ));
    let mut destination = Connection::open(&path)?;
    destination.busy_timeout(std::time::Duration::from_secs(5))?;
    let backup = Backup::new(store.connection(), &mut destination)?;
    backup.step(-1)?;
    drop(backup);
    Ok(path)
}

/// Reject entity rows that carry no readable knowledge: pure numbers, bare
/// punctuation, or a 1-character fragment. They stay in the raw layer so a later
/// promotion policy can still recover them, but they must never become Canonical
/// objects that pollute search and reading.
fn is_promotable(item: &RawItem) -> bool {
    if !item.legacy_kind.eq_ignore_ascii_case("concept") {
        return true;
    }
    let raw = &item.raw;
    // Entities carry `name`; chunks and issues carry usable content.
    let Some(name) = raw.get("name").and_then(serde_json::Value::as_str) else {
        return true;
    };
    let trimmed = name.trim();
    if trimmed.chars().count() < 2 {
        return false;
    }
    let has_letter_or_ideograph = trimmed
        .chars()
        .any(|c| c.is_alphabetic() && !c.is_ascii_digit());
    if !has_letter_or_ideograph {
        return false;
    }
    // "0.4 计算示例" style labels are numeric prefixes on real text; keep them.
    true
}

/// Mark a relation as quarantined with an explicit reason.
///
/// A relation that cannot be published is still information: losing it silently
/// makes the graph look smaller than the source without any way to notice.
fn quarantine_relation(store: &Store, external_id: &str, reason: &str) -> Result<()> {
    store.connection().execute(
        "UPDATE legacy_relations
         SET normalization_status='quarantine', status_reason=?3, updated_at=?4
         WHERE importer=?1 AND external_id=?2",
        params![IMPORTER, external_id, reason, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

/// Re-mark a legacy record as promoted after an import reset its status.
///
/// `import_legacy` rewrites normalization_status on every record it touches, so
/// re-running migration without this would leave a fully promoted corpus looking
/// like raw input.
fn restore_promoted_status(
    store: &Store,
    kind: &str,
    external_id: &str,
    knowledge_id: &KnowledgeId,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    if kind == "node" {
        store.connection().execute(
            "UPDATE legacy_records SET normalization_status='promoted', status_reason=NULL, updated_at=?3
             WHERE importer=?1 AND external_id=?2 AND normalization_status != 'promoted'",
            params![IMPORTER, external_id, now],
        )?;
        store.connection().execute(
            "UPDATE legacy_node_map SET knowledge_id=?3, normalization_status='promoted', updated_at=?4
             WHERE importer=?1 AND external_id=?2",
            params![IMPORTER, external_id, knowledge_id.as_str(), now],
        )?;
    } else {
        store.connection().execute(
            "UPDATE legacy_relations SET normalization_status='promoted', status_reason=NULL, updated_at=?3
             WHERE importer=?1 AND external_id=?2 AND normalization_status != 'promoted'",
            params![IMPORTER, external_id, now],
        )?;
    }
    Ok(())
}

fn promote_node(
    store: &mut Store,
    item: &RawItem,
    force: bool,
    summary: &mut PromotionSummary,
) -> Result<bool> {
    let knowledge_id = stable_knowledge_id("node", &item.external_id)?;
    if !force && is_current(store, &item.external_id, &item.content_hash, &knowledge_id)? {
        ensure_legacy_evidence(
            store,
            item,
            &knowledge_id,
            &current_revision(store, &knowledge_id)?,
        )?;
        restore_promoted_status(store, "node", &item.external_id, &knowledge_id)?;
        summary.evidence_linked += 1;
        return Ok(false);
    }
    let payload = node_payload(item)?;
    let expected = current_revision(store, &knowledge_id).ok();
    let receipt = publish(
        store,
        &knowledge_id,
        payload,
        expected,
        &item.external_id,
        &item.content_hash,
    )?;
    let revision = receipt_revision(&receipt)?;
    ensure_legacy_evidence(store, item, &knowledge_id, &revision)?;
    upsert_link(store, "node", item, &knowledge_id, &revision)?;
    store.connection().execute(
        "UPDATE legacy_records SET normalization_status='promoted',status_reason=NULL,updated_at=?3
         WHERE importer=?1 AND external_id=?2",
        params![IMPORTER, item.external_id, Utc::now().to_rfc3339()],
    )?;
    store.connection().execute(
        "UPDATE legacy_node_map SET knowledge_id=?3,normalization_status='promoted',updated_at=?4
         WHERE importer=?1 AND external_id=?2",
        params![
            IMPORTER,
            item.external_id,
            knowledge_id.as_str(),
            Utc::now().to_rfc3339()
        ],
    )?;
    summary.evidence_linked += 1;
    Ok(true)
}

fn promote_relation(
    store: &mut Store,
    relation: &RawRelation,
    force: bool,
    summary: &mut PromotionSummary,
) -> Result<bool> {
    let item = &relation.item;
    let knowledge_id = stable_knowledge_id("relation", &item.external_id)?;
    if !force && is_current(store, &item.external_id, &item.content_hash, &knowledge_id)? {
        ensure_legacy_evidence(
            store,
            item,
            &knowledge_id,
            &current_revision(store, &knowledge_id)?,
        )?;
        restore_promoted_status(store, "relation", &item.external_id, &knowledge_id)?;
        summary.evidence_linked += 1;
        return Ok(false);
    }
    let subject = relation.src.as_ref().ok_or_else(|| {
        EngineError::InvalidData(format!("relation {} has no subject", item.external_id))
    })?;
    let object = relation.dst.as_ref().ok_or_else(|| {
        EngineError::InvalidData(format!("relation {} has no object", item.external_id))
    })?;
    let Some(subject_id) = resolve_endpoint(store, subject)? else {
        // The endpoint was filtered by the quality gate. The relation cannot be
        // published without both participants, but the loss must stay visible:
        // record the reason so reconciliation and diagnostics can count it.
        quarantine_relation(
            store,
            &item.external_id,
            "endpoint_filtered_by_quality_gate",
        )?;
        summary.relations_quarantined += 1;
        return Ok(false);
    };
    let object_target = if relation.item.raw["dst_is_literal"].as_i64().unwrap_or(0) == 1 {
        ParticipantTarget::Literal {
            value: object.clone(),
            unit: None,
        }
    } else {
        let Some(object_id) = resolve_endpoint(store, object)? else {
            quarantine_relation(
                store,
                &item.external_id,
                "endpoint_filtered_by_quality_gate",
            )?;
            summary.relations_quarantined += 1;
            return Ok(false);
        };
        ParticipantTarget::Knowledge {
            id: object_id,
            basis_revision: None,
        }
    };
    let payload = CanonicalPayload::Assertion(AssertionPayload {
        form: AssertionForm::Relation,
        claim_text: None,
        relation: Some(RelationPayload {
            predicate_id: relation.predicate.clone(),
            participants: vec![
                RoleParticipant {
                    role_id: "subject".into(),
                    ordinal: 0,
                    target: ParticipantTarget::Knowledge {
                        id: subject_id,
                        basis_revision: None,
                    },
                },
                RoleParticipant {
                    role_id: "object".into(),
                    ordinal: 0,
                    target: object_target,
                },
            ],
            strength: None,
            distribution: None,
        }),
        valid: ValidInterval::unknown(),
    });
    let expected = current_revision(store, &knowledge_id).ok();
    let receipt = publish(
        store,
        &knowledge_id,
        payload,
        expected,
        &item.external_id,
        &item.content_hash,
    )?;
    let revision = receipt_revision(&receipt)?;
    ensure_legacy_evidence(store, item, &knowledge_id, &revision)?;
    upsert_link(store, "relation", item, &knowledge_id, &revision)?;
    store.connection().execute(
        "UPDATE legacy_relations SET normalization_status='promoted',status_reason=NULL,updated_at=?3
         WHERE importer=?1 AND external_id=?2",
        params![IMPORTER, item.external_id, Utc::now().to_rfc3339()],
    )?;
    summary.evidence_linked += 1;
    Ok(true)
}

fn publish(
    store: &mut Store,
    knowledge_id: &KnowledgeId,
    payload: CanonicalPayload,
    expected_revision: Option<RevisionId>,
    external_id: &str,
    content_hash: &str,
) -> Result<CommandReceipt> {
    CanonicalEngine::new(store).publish(
        knowledge_id.clone(),
        payload,
        expected_revision,
        CommandControl::new(
            "legacy-migrator",
            &format!("promote {external_id}"),
            &format!("legacy-promote:{PAYLOAD_VERSION}:{external_id}:{content_hash}"),
        ),
    )
}

fn ensure_legacy_evidence(
    store: &Store,
    item: &RawItem,
    knowledge_id: &KnowledgeId,
    revision: &RevisionId,
) -> Result<()> {
    let source_id = SourceId::from_value("src_memory_db_v1").map_err(EngineError::InvalidData)?;
    let source_revision_id = stable_source_revision_id(&item.external_id, &item.content_hash)?;
    let evidence_id = stable_evidence_id(&item.external_id, &item.content_hash)?;
    let service = EvidenceService::new(store);
    service.register_source(&source_id, "legacy_read_only", IMPORTER)?;
    service.register_source_revision(
        &source_revision_id,
        &source_id,
        item.raw["version"]
            .as_i64()
            .map(|version| version.to_string())
            .or_else(|| item.raw["created_at"].as_str().map(str::to_owned))
            .as_deref(),
        &item.content_hash,
        &Utc::now().to_rfc3339(),
    )?;
    let excerpt = item.raw["content"]
        .as_str()
        .filter(|content| !content.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or(serde_json::to_string(&item.raw)?);
    service.register_evidence(&RegisterEvidenceInput {
        evidence_id: &evidence_id,
        source_revision_id: &source_revision_id,
        locator: &item.external_id,
        excerpt: &excerpt,
        content_hash: &item.content_hash,
        subject_id: knowledge_id,
        subject_revision: revision,
        effect: "supports",
    })?;
    Ok(())
}

fn node_payload(item: &RawItem) -> Result<CanonicalPayload> {
    let raw = &item.raw;
    // Different legacy tables carry the display text in different columns.
    let name = first_text(raw, &["name", "title", "statement", "id", "file"])
        .unwrap_or_else(|| item.external_id.clone());
    let name = clip_name(&name, 80);
    let content = first_text(
        raw,
        &[
            "content",
            "description",
            "original_text",
            "statement",
            "evidence",
        ],
    )
    .unwrap_or_default();
    let aliases = raw["tags"]
        .as_str()
        .and_then(|tags| serde_json::from_str::<Vec<String>>(tags).ok())
        .unwrap_or_default();
    let kind = item.legacy_kind.to_ascii_lowercase();
    match kind.as_str() {
        "concept" => Ok(CanonicalPayload::Concept {
            name,
            aliases,
            summary: content,
        }),
        "topic" => Ok(CanonicalPayload::Topic {
            name,
            description: content,
        }),
        _ => {
            // Chunk-derived claims carry the source path in `file`; prefixing it
            // into claim_text poisons every title with an absolute path.
            let is_chunk =
                raw.get("file").and_then(Value::as_str).is_some() && raw.get("chunk_idx").is_some();
            let claim_text = if is_chunk {
                let trimmed = content.trim();
                if trimmed.is_empty() {
                    name
                } else {
                    trimmed.to_owned()
                }
            } else if content.trim().is_empty() {
                name
            } else {
                format!("{name}: {content}")
            };
            Ok(CanonicalPayload::Assertion(AssertionPayload {
                form: AssertionForm::Claim,
                claim_text: Some(claim_text),
                relation: None,
                valid: ValidInterval::unknown(),
            }))
        }
    }
}

fn first_text(raw: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = raw.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn clip_name(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    value.chars().take(max_chars).collect::<String>() + "…"
}

fn is_current(
    store: &Store,
    external_id: &str,
    content_hash: &str,
    knowledge_id: &KnowledgeId,
) -> Result<bool> {
    let Some(link) = load_link(store, external_id)? else {
        return Ok(false);
    };
    if link.knowledge_id != *knowledge_id || link.source_content_hash != content_hash {
        return Ok(false);
    }
    let Some(row) = object_row(store.connection(), knowledge_id)? else {
        return Ok(false);
    };
    if row.state != ObjectLifecycle::Active {
        return Err(EngineError::InvalidState(format!(
            "promoted legacy object {knowledge_id} is not active"
        )));
    }
    Ok(row.head_revision.as_ref() == Some(&link.revision_id))
}

fn current_revision(store: &Store, knowledge_id: &KnowledgeId) -> Result<RevisionId> {
    object_row(store.connection(), knowledge_id)?
        .and_then(|row| row.head_revision)
        .ok_or_else(|| EngineError::NotFound(format!("head revision for {knowledge_id}")))
}

fn receipt_revision(receipt: &CommandReceipt) -> Result<RevisionId> {
    receipt
        .head_revisions
        .first()
        .map(|revision| revision.revision_id.clone())
        .ok_or_else(|| EngineError::InvalidState("promotion receipt has no revision".into()))
}

fn upsert_link(
    store: &Store,
    kind: &str,
    item: &RawItem,
    knowledge_id: &KnowledgeId,
    revision: &RevisionId,
) -> Result<()> {
    let evidence_id = stable_evidence_id(&item.external_id, &item.content_hash)?;
    store.connection().execute(
        "INSERT INTO canonical_legacy_link(
            importer,external_id,link_kind,knowledge_id,revision_id,source_content_hash,evidence_id,promoted_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(importer,external_id,link_kind) DO UPDATE SET
            knowledge_id=excluded.knowledge_id,revision_id=excluded.revision_id,
            source_content_hash=excluded.source_content_hash,evidence_id=excluded.evidence_id,
            promoted_at=excluded.promoted_at",
        params![
            IMPORTER,
            item.external_id,
            kind,
            knowledge_id.as_str(),
            revision.as_str(),
            item.content_hash,
            evidence_id.as_str(),
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

fn inspect_item(
    store: &Store,
    kind: &str,
    external_id: &str,
    raw_json: &str,
    source_hash: &str,
    expected_id: &KnowledgeId,
    issues: &mut Vec<ReconciliationIssue>,
) -> Result<()> {
    let raw_table = if kind == "node" {
        "legacy_records"
    } else {
        "legacy_relations"
    };
    let raw_hash: Option<String> = store
        .connection()
        .query_row(
            &format!("SELECT content_hash FROM {raw_table} WHERE importer=?1 AND external_id=?2"),
            params![IMPORTER, external_id],
            |row| row.get(0),
        )
        .optional()?;
    match raw_hash {
        None => issues.push(issue(
            "raw_missing",
            external_id,
            expected_id,
            "source record is absent from the raw import layer",
        )),
        Some(hash) if hash != source_hash => issues.push(issue(
            "raw_stale",
            external_id,
            expected_id,
            "source content hash differs from the raw import layer; rerun import-legacy",
        )),
        _ => {}
    }
    let actual_hash = ContentHash::from_bytes(raw_json.as_bytes());
    if actual_hash.as_str() != source_hash {
        return Err(EngineError::InvalidData(
            "reconciliation hash computation mismatch".into(),
        ));
    }
    let Some(link) = load_link(store, external_id)? else {
        issues.push(issue(
            "promotion_missing",
            external_id,
            expected_id,
            "no Canonical legacy link exists",
        ));
        return Ok(());
    };
    if link.knowledge_id != *expected_id {
        issues.push(issue(
            "promotion_id_mismatch",
            external_id,
            &link.knowledge_id,
            "legacy link points to a different stable Canonical ID",
        ));
    }
    if link.source_content_hash != source_hash {
        issues.push(issue(
            "promotion_stale",
            external_id,
            &link.knowledge_id,
            "Canonical promotion is behind the current source content",
        ));
    }
    let Some(row) = object_row(store.connection(), &link.knowledge_id)? else {
        issues.push(issue(
            "canonical_missing",
            external_id,
            &link.knowledge_id,
            "linked Canonical object does not exist",
        ));
        return Ok(());
    };
    if row.state != ObjectLifecycle::Active {
        issues.push(issue(
            "canonical_inactive",
            external_id,
            &link.knowledge_id,
            format!("linked object is {}", row.state.as_str()),
        ));
        return Ok(());
    }
    let Some(head) = row.head_revision else {
        issues.push(issue(
            "canonical_head_missing",
            external_id,
            &link.knowledge_id,
            "active object has no head revision",
        ));
        return Ok(());
    };
    if head != link.revision_id {
        issues.push(issue(
            "canonical_head_advanced",
            external_id,
            &link.knowledge_id,
            "Canonical head differs from the promoted revision; later edits must be reviewed",
        ));
    }
    let evidence: Option<String> = store
        .connection()
        .query_row(
            "SELECT evidence_id FROM canonical_evidence_link
             WHERE evidence_id=?1 AND subject_id=?2 AND subject_revision=?3",
            params![
                link.evidence_id.as_str(),
                link.knowledge_id.as_str(),
                head.as_str()
            ],
            |row| row.get(0),
        )
        .optional()?;
    if evidence.is_none() {
        issues.push(issue(
            "evidence_gap",
            external_id,
            &link.knowledge_id,
            "current Canonical head is not linked to the promoted evidence",
        ));
    }
    Ok(())
}

fn inspect_participant(
    store: &Store,
    relation_id: &KnowledgeId,
    external_id: &str,
    role: &str,
    expected_knowledge: Option<&KnowledgeId>,
    expected_literal: Option<&str>,
    issues: &mut Vec<ReconciliationIssue>,
) -> Result<()> {
    let Some(head) = current_revision(store, relation_id).ok() else {
        return Ok(());
    };
    let participant: Option<(Option<String>, Option<String>)> = store
        .connection()
        .query_row(
            "SELECT target_id,literal_value FROM relation_participant
             WHERE revision_id=?1 AND role_id=?2 AND ordinal=0",
            params![head.as_str(), role],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let matched = match (participant, expected_knowledge, expected_literal) {
        (Some((target, _)), Some(expected), None) => target.as_deref() == Some(expected.as_str()),
        (Some((_, literal)), None, Some(expected)) => literal.as_deref() == Some(expected),
        _ => false,
    };
    if !matched {
        issues.push(issue(
            "relation_endpoint_mismatch",
            external_id,
            relation_id,
            format!("{role} participant differs from the promoted legacy endpoint"),
        ));
    }
    Ok(())
}

fn read_raw_nodes_batch(store: &Store, offset: i64, limit: i64) -> Result<Vec<RawItem>> {
    let mut statement = store.connection().prepare(
        "SELECT external_id,legacy_kind,raw_json,content_hash FROM legacy_records
         WHERE importer=?1 ORDER BY external_id LIMIT ?2 OFFSET ?3",
    )?;
    let rows = statement.query_map(params![IMPORTER, limit, offset], |row| {
        Ok(RawItem {
            external_id: row.get(0)?,
            legacy_kind: row.get(1)?,
            raw: serde_json::from_str(&row.get::<_, String>(2)?).map_err(json_sql_error)?,
            content_hash: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn read_raw_relations_batch(store: &Store, offset: i64, limit: i64) -> Result<Vec<RawRelation>> {
    let mut statement = store.connection().prepare(
        "SELECT external_id,src,dst,predicate,raw_json,content_hash,normalization_status
         FROM legacy_relations WHERE importer=?1 ORDER BY external_id LIMIT ?2 OFFSET ?3",
    )?;
    let rows = statement.query_map(params![IMPORTER, limit, offset], |row| {
        Ok(RawRelation {
            item: RawItem {
                external_id: row.get(0)?,
                legacy_kind: "relation".into(),
                raw: serde_json::from_str(&row.get::<_, String>(4)?).map_err(json_sql_error)?,
                content_hash: row.get(5)?,
            },
            src: row.get(1)?,
            dst: row.get(2)?,
            predicate: row.get(3)?,
            normalization_status: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn load_link(store: &Store, external_id: &str) -> Result<Option<LegacyLink>> {
    store
        .connection()
        .query_row(
            "SELECT knowledge_id,revision_id,source_content_hash,evidence_id
             FROM canonical_legacy_link WHERE importer=?1 AND external_id=?2",
            params![IMPORTER, external_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
        .map(|(knowledge_id, revision_id, hash, evidence_id)| {
            Ok(LegacyLink {
                knowledge_id: KnowledgeId::from_value(knowledge_id)
                    .map_err(EngineError::InvalidData)?,
                revision_id: RevisionId::from_value(revision_id)
                    .map_err(EngineError::InvalidData)?,
                source_content_hash: hash,
                evidence_id: EvidenceId::from_value(evidence_id)
                    .map_err(EngineError::InvalidData)?,
            })
        })
        .transpose()
}

fn count_links(store: &Store, kind: &str) -> Result<u64> {
    let count: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_legacy_link WHERE importer=?1 AND link_kind=?2",
        params![IMPORTER, kind],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as u64)
}

fn stable_knowledge_id(kind: &str, external_id: &str) -> Result<KnowledgeId> {
    let prefix = if kind == "node" {
        "kno_legacy_n_"
    } else {
        "kno_legacy_r_"
    };
    KnowledgeId::from_value(format!("{prefix}{}", stable_suffix(external_id)))
        .map_err(EngineError::InvalidData)
}

/// Resolve a raw endpoint id against every promoted node namespace.
/// Legacy citations can point at knodes, entities or chunks, so the mapping must
/// follow the record that actually exists rather than assuming `knodes:`.
fn resolve_endpoint(store: &Store, id: &str) -> Result<Option<KnowledgeId>> {
    for prefix in ["knodes", "entities", "chunks"] {
        let external_id = format!("{prefix}:{id}");
        let Some(raw_json) = store
            .connection()
            .query_row(
                "SELECT raw_json FROM legacy_records WHERE importer=?1 AND external_id=?2",
                params![IMPORTER, external_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            continue;
        };
        // A relation endpoint only resolves when that node was actually
        // promoted; filtered junk must not reappear through a relation.
        let raw = RawItem {
            external_id: external_id.clone(),
            legacy_kind: if external_id.starts_with("entities:") {
                "concept".to_owned()
            } else {
                "claim".to_owned()
            },
            raw: serde_json::from_str(&raw_json)?,
            content_hash: String::new(),
        };
        if !is_promotable(&raw) {
            continue;
        }
        return stable_knowledge_id("node", &external_id).map(Some);
    }
    Ok(None)
}

fn stable_source_revision_id(external_id: &str, hash: &str) -> Result<SourceRevisionId> {
    SourceRevisionId::from_value(format!(
        "srev_legacy_{}",
        stable_suffix(&format!("{external_id}:{hash}"))
    ))
    .map_err(EngineError::InvalidData)
}

fn stable_evidence_id(external_id: &str, hash: &str) -> Result<EvidenceId> {
    EvidenceId::from_value(format!(
        "evi_legacy_{}",
        stable_suffix(&format!("{external_id}:{hash}"))
    ))
    .map_err(EngineError::InvalidData)
}

fn stable_suffix(value: &str) -> String {
    let hash = ContentHash::from_bytes(value.as_bytes());
    let value = hash
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(hash.as_str());
    value[..24].to_owned()
}

fn issue(
    kind: &str,
    external_id: &str,
    knowledge_id: &KnowledgeId,
    detail: impl Into<String>,
) -> ReconciliationIssue {
    ReconciliationIssue {
        kind: kind.into(),
        external_id: external_id.into(),
        knowledge_id: Some(knowledge_id.clone()),
        detail: detail.into(),
    }
}

fn json_sql_error(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import_legacy;

    fn source_database(path: &Path) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE knodes (
                    id TEXT PRIMARY KEY,node_type TEXT NOT NULL,name TEXT NOT NULL,
                    content TEXT NOT NULL,hall TEXT NOT NULL,tags TEXT DEFAULT '[]',
                    is_a TEXT,part_of TEXT,instance_of TEXT,complexity_tier TEXT DEFAULT 'concrete',
                    skill_required TEXT,authority TEXT DEFAULT 'draft',confidence REAL DEFAULT 0.8,
                    source_file TEXT,provenance TEXT,created_at TEXT DEFAULT '2026-01-01',
                    last_validated TEXT,deleted_at TEXT,version INTEGER DEFAULT 0
                );
                CREATE TABLE knode_relations (
                    id TEXT PRIMARY KEY,src TEXT,pred TEXT,dst TEXT,dst_is_literal INTEGER DEFAULT 0,
                    props TEXT DEFAULT '{}',confidence REAL DEFAULT 0.8,authority TEXT DEFAULT 'inferred',
                    created_at TEXT,superseded_at TEXT
                );
                CREATE TABLE knode_semantic (
                    id TEXT PRIMARY KEY,src TEXT,sem_type TEXT,dst TEXT,direction TEXT DEFAULT 'directed',
                    props TEXT DEFAULT '{}',confidence REAL DEFAULT 0.8,authority TEXT DEFAULT 'inferred',
                    created_at TEXT,superseded_at TEXT
                );
                INSERT INTO knodes(id,node_type,name,content,hall) VALUES
                    ('n1','Concept','One','first','knowledge'),
                    ('n2','Fact','Two','second','knowledge');
                INSERT INTO knode_relations(id,src,pred,dst) VALUES ('r1','n1','RELATED_TO','n2');
                INSERT INTO knode_semantic(id,src,sem_type,dst) VALUES ('s1','n1','SUPPORTS','missing');",
            )
            .unwrap();
    }

    #[test]
    fn promotion_reconciliation_and_rollback_cover_legacy_lifecycle() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("legacy.db");
        source_database(&source);
        let root = directory.path().join("new");
        let mut store = Store::open(&root).unwrap();
        import_legacy(&mut store, &source).unwrap();
        let first = promote_legacy(&mut store).unwrap();
        assert_eq!((first.nodes_published, first.relations_published), (2, 1));
        assert_eq!(first.quarantined, 1);
        assert_eq!(first.evidence_linked, 3);
        let report = reconcile_legacy(&store, &source).unwrap();
        assert_eq!(report.status, "matched");
        assert!(report.issues.is_empty());

        let repeated = promote_legacy(&mut store).unwrap();
        assert_eq!(repeated.nodes_published, 0);
        assert_eq!(repeated.relations_published, 0);
        assert_eq!(repeated.unchanged, 3);

        let connection = Connection::open(&source).unwrap();
        connection
            .execute(
                "UPDATE knodes SET content='first updated',version=1 WHERE id='n1'",
                [],
            )
            .unwrap();
        drop(connection);
        import_legacy(&mut store, &source).unwrap();
        let updated = promote_legacy(&mut store).unwrap();
        assert_eq!(updated.nodes_published, 1);
        assert_eq!(updated.relations_published, 0);
        assert_eq!(reconcile_legacy(&store, &source).unwrap().status, "matched");

        let restored = rollback_legacy(&mut store, &first.backup, true).unwrap();
        assert_eq!(restored.status, "restored");
        drop(store);
        let store = Store::open(&root).unwrap();
        let after = reconcile_legacy(&store, &source).unwrap();
        assert_eq!(after.status, "attention_required");
        assert!(after
            .issues
            .iter()
            .any(|issue| issue.kind == "promotion_missing" || issue.kind == "raw_stale"));
    }

    #[test]
    fn reconciliation_distinguishes_later_canonical_edits() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("legacy.db");
        source_database(&source);
        let mut store = Store::open(directory.path().join("new")).unwrap();
        import_legacy(&mut store, &source).unwrap();
        promote_legacy(&mut store).unwrap();
        let id = stable_knowledge_id("node", "knodes:n1").unwrap();
        let expected = current_revision(&store, &id).unwrap();
        CanonicalEngine::new(&mut store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: "One".into(),
                    aliases: vec![],
                    summary: "A later independent Canonical edit".into(),
                },
                Some(expected),
                CommandControl::new("editor", "later edit", "later-edit"),
            )
            .unwrap();
        let report = reconcile_legacy(&store, &source).unwrap();
        assert_eq!(report.status, "attention_required");
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.kind == "canonical_head_advanced"));
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.kind == "evidence_gap"));
    }
}
