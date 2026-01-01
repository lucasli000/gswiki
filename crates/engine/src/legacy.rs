use crate::{EngineError, Result, Store};
use chrono::Utc;
use gswiki_domain::ContentHash;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, fs, path::Path};

pub(crate) const IMPORTER: &str = "memory_db_v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportSummary {
    pub nodes: u64,
    pub relations: u64,
    pub quarantined: u64,
    pub active_endpoint_relations: u64,
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
}

#[derive(Debug)]
pub(crate) struct LegacyRecord {
    pub(crate) external_id: String,
    pub(crate) kind: String,
    pub(crate) raw: Value,
}

#[derive(Debug)]
pub(crate) struct LegacyRelation {
    pub(crate) external_id: String,
    pub(crate) family: String,
    pub(crate) src: Option<String>,
    pub(crate) dst: Option<String>,
    pub(crate) predicate: String,
    pub(crate) raw: Value,
}

pub fn import_legacy(store: &mut Store, source: impl AsRef<Path>) -> Result<LegacyImportSummary> {
    let source = source.as_ref();
    let source_canonical = fs::canonicalize(source)?;
    let destination_canonical = fs::canonicalize(store.db_path())?;
    if source_canonical == destination_canonical {
        return Err(EngineError::InvalidData(
            "legacy source and destination must be different databases".into(),
        ));
    }

    let source_db = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source_db.busy_timeout(std::time::Duration::from_secs(5))?;
    source_db.execute_batch("PRAGMA query_only = ON;")?;

    // Lightweight ID sets for quarantine checks.
    let node_ids: HashSet<String> = source_db
        .prepare("SELECT id FROM knodes WHERE deleted_at IS NULL")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?;
    let entity_ids: HashSet<String> = table_query_ids(&source_db, "entities", "id")?;
    let all_valid: HashSet<String> = node_ids.iter().chain(entity_ids.iter()).cloned().collect();

    let mut summary = LegacyImportSummary {
        nodes: 0,
        relations: 0,
        quarantined: 0,
        active_endpoint_relations: 0,
        inserted: 0,
        updated: 0,
        unchanged: 0,
    };
    let now = Utc::now().to_rfc3339();

    // Batch-import node-like tables.
    for table in [
        "knodes",
        "entities",
        "chunks",
        "trading_kb_issues",
        "reasoning_axioms",
    ] {
        let mut offset: i64 = 0;
        loop {
            let batch = read_node_batch(&source_db, table, offset, 10)?;
            if batch.is_empty() {
                break;
            }
            let batch_len = batch.len() as u64;
            summary.nodes += batch_len;
            let transaction = store.connection_mut().transaction()?;
            for node in &batch {
                let raw_json = serde_json::to_string(&node.raw)?;
                let hash = ContentHash::from_bytes(raw_json.as_bytes());
                match upsert_record(&transaction, node, &raw_json, &hash, &now)? {
                    Change::Inserted => summary.inserted += 1,
                    Change::Updated => summary.updated += 1,
                    Change::Unchanged => summary.unchanged += 1,
                }
                transaction.execute(
                    "INSERT INTO legacy_node_map (
                        importer, external_id, knowledge_id, normalization_status, updated_at
                     ) VALUES (?1, ?2, NULL, 'raw_only', ?3)
                     ON CONFLICT(importer, external_id) DO UPDATE SET
                        normalization_status = 'raw_only', updated_at = excluded.updated_at",
                    params![IMPORTER, node.external_id, now],
                )?;
            }
            transaction.commit()?;
            offset += 10;
            if batch_len < 10 {
                break;
            }
        }
    }

    // Batch-import relation-like tables.
    for table in [
        "knode_relations",
        "knode_semantic",
        "relations",
        "knode_cites",
    ] {
        let mut offset: i64 = 0;
        loop {
            let mut batch = read_relation_batch(&source_db, table, offset, 10)?;
            if batch.is_empty() {
                break;
            }
            // Quarantine check: verify endpoints exist in valid ID sets.
            for relation in &mut batch {
                if relation.raw.get("quarantine_reason").is_some() {
                    continue;
                }
                let src_ok = relation
                    .src
                    .as_ref()
                    .is_some_and(|id| all_valid.contains(id));
                let dst_literal = relation.raw["dst_is_literal"].as_i64().unwrap_or(0) == 1;
                let dst_ok = dst_literal
                    || relation
                        .dst
                        .as_ref()
                        .is_some_and(|id| all_valid.contains(id));
                if !(src_ok && dst_ok) {
                    let reason = match table {
                        "relations" => "unresolved_entity_endpoint",
                        "knode_cites" => "unresolved_cite_endpoint",
                        _ => "unresolved_active_node_endpoint",
                    };
                    relation.raw["quarantine_reason"] = json!(reason);
                }
            }
            let batch_len = batch.len() as u64;
            summary.relations += batch_len;
            let transaction = store.connection_mut().transaction()?;
            for relation in &batch {
                let raw_json = serde_json::to_string(&relation.raw)?;
                let hash = ContentHash::from_bytes(raw_json.as_bytes());
                let quarantined = relation.raw.get("quarantine_reason").is_some();
                if quarantined {
                    summary.quarantined += 1;
                } else {
                    summary.active_endpoint_relations += 1;
                }
                match upsert_relation(&transaction, relation, &raw_json, &hash, quarantined, &now)?
                {
                    Change::Inserted => summary.inserted += 1,
                    Change::Updated => summary.updated += 1,
                    Change::Unchanged => summary.unchanged += 1,
                }
            }
            transaction.commit()?;
            offset += 10;
            if batch_len < 10 {
                break;
            }
        }
    }

    drop(source_db);
    Ok(summary)
}

fn table_query_ids(connection: &Connection, table: &str, column: &str) -> Result<HashSet<String>> {
    if !table_exists(connection, table)? {
        return Ok(HashSet::new());
    }
    let ids = connection
        .prepare(&format!("SELECT {column} FROM [{table}]"))?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(ids)
}

fn read_node_batch(
    connection: &Connection,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<Vec<LegacyRecord>> {
    if !table_exists(connection, table)? {
        return Ok(Vec::new());
    }
    let sql = match table {
        "knodes" => "SELECT id, node_type, name, content, hall, tags, is_a, part_of, instance_of,
                complexity_tier, skill_required, authority, confidence, source_file,
                provenance, created_at, last_validated, version
         FROM knodes WHERE deleted_at IS NULL ORDER BY id LIMIT ?1 OFFSET ?2",
        "entities" => "SELECT id, name, entity_type, description, source_chunk_id, properties, created_at
         FROM entities ORDER BY id LIMIT ?1 OFFSET ?2",
        "chunks" => "SELECT id, file, chunk_idx, content, tags, updated_at, materiality, stability, access_count
         FROM chunks ORDER BY id LIMIT ?1 OFFSET ?2",
        "trading_kb_issues" => "SELECT id, severity, category, title, page, original_text, issue_description, suggestion, status, created_at
         FROM trading_kb_issues ORDER BY id LIMIT ?1 OFFSET ?2",
        "reasoning_axioms" => "SELECT id, domain, statement, justification, boundary, confidence, authority, source, project
         FROM reasoning_axioms ORDER BY id LIMIT ?1 OFFSET ?2",
        _ => return Ok(Vec::new()),
    };
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params![limit, offset], |row| {
        Ok(match table {
            "knodes" => LegacyRecord {
                external_id: format!("knodes:{}", row.get::<_, String>(0)?),
                kind: row.get::<_, String>(1)?,
                raw: json!({"id": row.get::<_, String>(0)?, "node_type": row.get::<_, String>(1)?, "name": row.get::<_, String>(2)?, "content": row.get::<_, String>(3)?, "hall": row.get::<_, String>(4)?, "tags": row.get::<_, String>(5)?, "is_a": row.get::<_, Option<String>>(6)?, "part_of": row.get::<_, Option<String>>(7)?, "instance_of": row.get::<_, Option<String>>(8)?, "complexity_tier": row.get::<_, String>(9)?, "skill_required": row.get::<_, Option<String>>(10)?, "authority": row.get::<_, String>(11)?, "confidence": row.get::<_, f64>(12)?, "source_file": row.get::<_, Option<String>>(13)?, "provenance": row.get::<_, Option<String>>(14)?, "created_at": row.get::<_, String>(15)?, "last_validated": row.get::<_, Option<String>>(16)?, "version": row.get::<_, i64>(17)?}),
            },
            "entities" => LegacyRecord {
                external_id: format!("entities:{}", row.get::<_, String>(0)?),
                kind: row.get::<_, String>(2)?,
                raw: json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?, "entity_type": row.get::<_, String>(2)?, "description": row.get::<_, String>(3)?, "source_chunk_id": row.get::<_, String>(4)?, "properties": row.get::<_, Option<String>>(5)?, "created_at": row.get::<_, Option<String>>(6)?}),
            },
            "chunks" => LegacyRecord {
                external_id: format!("chunks:{}", row.get::<_, String>(0)?),
                kind: "claim".into(),
                raw: json!({"id": row.get::<_, String>(0)?, "file": row.get::<_, String>(1)?, "chunk_idx": row.get::<_, i64>(2)?, "content": row.get::<_, String>(3)?, "tags": row.get::<_, Option<String>>(4)?, "updated_at": row.get::<_, Option<String>>(5)?, "materiality": row.get::<_, Option<String>>(6)?, "stability": row.get::<_, Option<f64>>(7)?, "access_count": row.get::<_, i64>(8)?}),
            },
            "trading_kb_issues" => LegacyRecord {
                external_id: format!("trading_kb_issues:{}", row.get::<_, i64>(0)?),
                kind: "claim".into(),
                raw: json!({"id": row.get::<_, i64>(0)?, "severity": row.get::<_, Option<String>>(1)?, "category": row.get::<_, Option<String>>(2)?, "title": row.get::<_, Option<String>>(3)?, "page": row.get::<_, Option<String>>(4)?, "original_text": row.get::<_, Option<String>>(5)?, "issue_description": row.get::<_, Option<String>>(6)?, "suggestion": row.get::<_, Option<String>>(7)?, "status": row.get::<_, Option<String>>(8)?, "created_at": row.get::<_, Option<String>>(9)?}),
            },
            "reasoning_axioms" => LegacyRecord {
                external_id: format!("reasoning_axioms:{}", row.get::<_, String>(0)?),
                kind: "concept".into(),
                raw: json!({"id": row.get::<_, String>(0)?, "domain": row.get::<_, Option<String>>(1)?, "statement": row.get::<_, String>(2)?, "justification": row.get::<_, Option<String>>(3)?, "boundary": row.get::<_, Option<String>>(4)?, "confidence": row.get::<_, Option<f64>>(5)?, "authority": row.get::<_, Option<String>>(6)?, "source": row.get::<_, Option<String>>(7)?, "project": row.get::<_, Option<String>>(8)?}),
            },
            _ => unreachable!(),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn read_relation_batch(
    connection: &Connection,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<Vec<LegacyRelation>> {
    if !table_exists(connection, table)? {
        return Ok(Vec::new());
    }
    let sql = match table {
        "knode_relations" => "SELECT id, src, pred, dst, dst_is_literal, props, confidence, authority, created_at FROM knode_relations WHERE superseded_at IS NULL ORDER BY id LIMIT ?1 OFFSET ?2",
        "knode_semantic" => "SELECT id, src, sem_type, dst, direction, props, confidence, authority, created_at FROM knode_semantic WHERE superseded_at IS NULL ORDER BY id LIMIT ?1 OFFSET ?2",
        "relations" => "SELECT id, from_id, to_id, rel_type, chain_type, weight, context, source_chunk_id, created_at FROM relations ORDER BY id LIMIT ?1 OFFSET ?2",
        "knode_cites" => "SELECT src, dst, context, strength, created_at FROM knode_cites ORDER BY src, dst LIMIT ?1 OFFSET ?2",
        _ => return Ok(Vec::new()),
    };
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params![limit, offset], |row| {
        Ok(match table {
            "knode_relations" => {
                let id: String = row.get(0)?;
                let src: Option<String> = row.get(1)?;
                let dst: Option<String> = row.get(3)?;
                let dst_lit: i64 = row.get(4)?;
                let mut raw = json!({"id": id, "src": src, "predicate": row.get::<_, String>(2)?, "dst": dst, "dst_is_literal": dst_lit, "props": row.get::<_, String>(5)?, "confidence": row.get::<_, f64>(6)?, "authority": row.get::<_, String>(7)?, "created_at": row.get::<_, Option<String>>(8)?});
                if src.is_none() || (dst_lit != 1 && dst.is_none()) { raw["quarantine_reason"] = json!("unresolved_active_node_endpoint"); }
                LegacyRelation { external_id: format!("knode_relations:{id}"), family: "knode_relations".into(), src, predicate: row.get(2)?, dst, raw }
            },
            "knode_semantic" => {
                let id: String = row.get(0)?;
                let src: Option<String> = row.get(1)?;
                let dst: Option<String> = row.get(3)?;
                let mut raw = json!({"id": id, "src": src, "predicate": row.get::<_, String>(2)?, "dst": dst, "dst_is_literal": 0, "direction": row.get::<_, String>(4)?, "props": row.get::<_, String>(5)?, "confidence": row.get::<_, f64>(6)?, "authority": row.get::<_, String>(7)?, "created_at": row.get::<_, Option<String>>(8)?});
                if src.is_none() || dst.is_none() { raw["quarantine_reason"] = json!("unresolved_active_node_endpoint"); }
                LegacyRelation { external_id: format!("knode_semantic:{id}"), family: "knode_semantic".into(), src, predicate: row.get(2)?, dst, raw }
            },
            "relations" => {
                let id: String = row.get(0)?;
                let src: Option<String> = row.get(1)?;
                let dst: Option<String> = row.get(2)?;
                let mut raw = json!({"id": id, "from_id": src, "to_id": dst, "rel_type": row.get::<_, String>(3)?, "chain_type": row.get::<_, Option<String>>(4)?, "weight": row.get::<_, Option<f64>>(5)?, "context": row.get::<_, Option<String>>(6)?, "source_chunk_id": row.get::<_, Option<String>>(7)?, "created_at": row.get::<_, Option<String>>(8)?});
                if src.is_none() || dst.is_none() { raw["quarantine_reason"] = json!("unresolved_entity_endpoint"); }
                LegacyRelation { external_id: format!("relations:{id}"), family: "relations".into(), src, predicate: row.get(3)?, dst, raw }
            },
            "knode_cites" => {
                let src: String = row.get(0)?;
                let dst: String = row.get(1)?;
                let mut raw = json!({"src": src, "dst": dst, "context": row.get::<_, Option<String>>(2)?, "strength": row.get::<_, Option<f64>>(3)?, "created_at": row.get::<_, Option<String>>(4)?});
                raw["quarantine_reason"] = json!("unresolved_cite_endpoint");
                LegacyRelation { external_id: format!("knode_cites:{src}:{dst}"), family: "knode_cites".into(), src: Some(src), predicate: "CITES".into(), dst: Some(dst), raw }
            },
            _ => unreachable!(),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

#[derive(Debug, Clone, Copy)]
enum Change {
    Inserted,
    Updated,
    Unchanged,
}

fn upsert_record(
    transaction: &Transaction<'_>,
    record: &LegacyRecord,
    raw_json: &str,
    hash: &ContentHash,
    now: &str,
) -> Result<Change> {
    let existing = transaction
        .query_row(
            "SELECT content_hash FROM legacy_records WHERE importer = ?1 AND external_id = ?2",
            params![IMPORTER, record.external_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let change = match &existing {
        None => Change::Inserted,
        Some(value) if value != hash.as_str() => Change::Updated,
        _ => Change::Unchanged,
    };
    transaction.execute(
        "INSERT INTO legacy_records (
            importer, external_id, legacy_kind, raw_json, content_hash,
            normalization_status, status_reason, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'raw_only', NULL, ?6)
         ON CONFLICT(importer, external_id) DO UPDATE SET
            legacy_kind = excluded.legacy_kind,
            raw_json = excluded.raw_json,
            content_hash = excluded.content_hash,
            normalization_status = 'raw_only',
            status_reason = NULL,
            updated_at = excluded.updated_at",
        params![
            IMPORTER,
            record.external_id,
            record.kind,
            raw_json,
            hash.as_str(),
            now
        ],
    )?;
    Ok(change)
}

fn upsert_relation(
    transaction: &Transaction<'_>,
    relation: &LegacyRelation,
    raw_json: &str,
    hash: &ContentHash,
    quarantined: bool,
    now: &str,
) -> Result<Change> {
    let existing = transaction
        .query_row(
            "SELECT content_hash FROM legacy_relations WHERE importer = ?1 AND external_id = ?2",
            params![IMPORTER, relation.external_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let change = match &existing {
        None => Change::Inserted,
        Some(value) if value != hash.as_str() => Change::Updated,
        _ => Change::Unchanged,
    };
    let status = if quarantined {
        "quarantine"
    } else {
        "raw_only"
    };
    let reason = if quarantined {
        Some("unresolved_active_node_endpoint")
    } else {
        None
    };
    transaction.execute(
        "INSERT INTO legacy_relations (
            importer, external_id, relation_family, src, dst, predicate,
            raw_json, content_hash, normalization_status, status_reason, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(importer, external_id) DO UPDATE SET
            relation_family = excluded.relation_family,
            src = excluded.src, dst = excluded.dst, predicate = excluded.predicate,
            raw_json = excluded.raw_json, content_hash = excluded.content_hash,
            normalization_status = excluded.normalization_status,
            status_reason = excluded.status_reason, updated_at = excluded.updated_at",
        params![
            IMPORTER,
            relation.external_id,
            relation.family,
            relation.src,
            relation.dst,
            relation.predicate,
            raw_json,
            hash.as_str(),
            status,
            reason,
            now
        ],
    )?;
    Ok(change)
}

pub(crate) fn read_nodes(connection: &Connection) -> Result<Vec<LegacyRecord>> {
    let mut statement = connection.prepare(
        "SELECT id, node_type, name, content, hall, tags, is_a, part_of, instance_of,
                complexity_tier, skill_required, authority, confidence, source_file,
                provenance, created_at, last_validated, version
         FROM knodes WHERE deleted_at IS NULL",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(LegacyRecord {
            external_id: format!("knodes:{}", row.get::<_, String>(0)?),
            kind: row.get::<_, String>(1)?,
            raw: json!({
                "id": row.get::<_, String>(0)?,
                "node_type": row.get::<_, String>(1)?,
                "name": row.get::<_, String>(2)?,
                "content": row.get::<_, String>(3)?,
                "hall": row.get::<_, String>(4)?,
                "tags": row.get::<_, String>(5)?,
                "is_a": row.get::<_, Option<String>>(6)?,
                "part_of": row.get::<_, Option<String>>(7)?,
                "instance_of": row.get::<_, Option<String>>(8)?,
                "complexity_tier": row.get::<_, String>(9)?,
                "skill_required": row.get::<_, Option<String>>(10)?,
                "authority": row.get::<_, String>(11)?,
                "confidence": row.get::<_, f64>(12)?,
                "source_file": row.get::<_, Option<String>>(13)?,
                "provenance": row.get::<_, Option<String>>(14)?,
                "created_at": row.get::<_, String>(15)?,
                "last_validated": row.get::<_, Option<String>>(16)?,
                "version": row.get::<_, i64>(17)?
            }),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub(crate) fn read_relation_families(connection: &Connection) -> Result<Vec<LegacyRelation>> {
    let mut output = Vec::new();
    {
        let mut statement = connection.prepare(
            "SELECT id, src, pred, dst, dst_is_literal, props, confidence, authority, created_at
             FROM knode_relations WHERE superseded_at IS NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(LegacyRelation {
                external_id: format!("knode_relations:{}", row.get::<_, String>(0)?),
                family: "knode_relations".into(),
                src: row.get::<_, Option<String>>(1)?,
                predicate: row.get::<_, String>(2)?,
                dst: row.get::<_, Option<String>>(3)?,
                raw: json!({
                    "id": row.get::<_, String>(0)?,
                    "src": row.get::<_, Option<String>>(1)?,
                    "predicate": row.get::<_, String>(2)?,
                    "dst": row.get::<_, Option<String>>(3)?,
                    "dst_is_literal": row.get::<_, i64>(4)?,
                    "props": row.get::<_, String>(5)?,
                    "confidence": row.get::<_, f64>(6)?,
                    "authority": row.get::<_, String>(7)?,
                    "created_at": row.get::<_, Option<String>>(8)?
                }),
            })
        })?;
        output.extend(rows.collect::<std::result::Result<Vec<_>, _>>()?);
    }
    {
        let mut statement = connection.prepare(
            "SELECT id, src, sem_type, dst, direction, props, confidence, authority, created_at
             FROM knode_semantic WHERE superseded_at IS NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(LegacyRelation {
                external_id: format!("knode_semantic:{}", row.get::<_, String>(0)?),
                family: "knode_semantic".into(),
                src: row.get::<_, Option<String>>(1)?,
                predicate: row.get::<_, String>(2)?,
                dst: row.get::<_, Option<String>>(3)?,
                raw: json!({
                    "id": row.get::<_, String>(0)?,
                    "src": row.get::<_, Option<String>>(1)?,
                    "predicate": row.get::<_, String>(2)?,
                    "dst": row.get::<_, Option<String>>(3)?,
                    "dst_is_literal": 0,
                    "direction": row.get::<_, String>(4)?,
                    "props": row.get::<_, String>(5)?,
                    "confidence": row.get::<_, f64>(6)?,
                    "authority": row.get::<_, String>(7)?,
                    "created_at": row.get::<_, Option<String>>(8)?
                }),
            })
        })?;
        output.extend(rows.collect::<std::result::Result<Vec<_>, _>>()?);
    }
    Ok(output)
}

fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_is_complete_and_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("legacy.db");
        let legacy = Connection::open(&source).unwrap();
        legacy.execute_batch(
            "CREATE TABLE knodes (
                id TEXT PRIMARY KEY, node_type TEXT NOT NULL, name TEXT NOT NULL,
                content TEXT NOT NULL, hall TEXT NOT NULL, tags TEXT DEFAULT '[]',
                is_a TEXT, part_of TEXT, instance_of TEXT, complexity_tier TEXT DEFAULT 'concrete',
                skill_required TEXT, authority TEXT DEFAULT 'draft', confidence REAL DEFAULT 0.8,
                source_file TEXT, provenance TEXT, created_at TEXT DEFAULT '2026-01-01',
                last_validated TEXT, deleted_at TEXT, version INTEGER DEFAULT 0
            );
            CREATE TABLE knode_relations (
                id TEXT PRIMARY KEY, src TEXT, pred TEXT, dst TEXT, dst_is_literal INTEGER DEFAULT 0,
                props TEXT DEFAULT '{}', confidence REAL DEFAULT 0.8, authority TEXT DEFAULT 'inferred',
                created_at TEXT, superseded_at TEXT
            );
            CREATE TABLE knode_semantic (
                id TEXT PRIMARY KEY, src TEXT, sem_type TEXT, dst TEXT, direction TEXT DEFAULT 'directed',
                props TEXT DEFAULT '{}', confidence REAL DEFAULT 0.8, authority TEXT DEFAULT 'inferred',
                created_at TEXT, superseded_at TEXT
            );
            INSERT INTO knodes(id,node_type,name,content,hall) VALUES
                ('n1','Concept','One','first','knowledge'),
                ('n2','Fact','Two','second','knowledge');
            INSERT INTO knode_relations(id,src,pred,dst) VALUES ('r1','n1','RELATED_TO','n2');
            INSERT INTO knode_semantic(id,src,sem_type,dst) VALUES ('s1','n1','SUPPORTS','missing');",
        )
        .unwrap();
        drop(legacy);

        let mut store = Store::open(directory.path().join("new")).unwrap();
        let first = import_legacy(&mut store, &source).unwrap();
        assert_eq!((first.nodes, first.relations, first.quarantined), (2, 2, 1));
        assert_eq!(first.active_endpoint_relations, 1);
        assert_eq!(first.inserted, 4);
        let second = import_legacy(&mut store, &source).unwrap();
        assert_eq!(second.unchanged, 4);
        assert_eq!(store.legacy_counts().unwrap(), (2, 2, 1));
    }
}
