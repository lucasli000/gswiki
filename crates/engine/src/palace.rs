//! Import the legacy dual-palace memory database (`dual-palace-memory.db`).
//!
//! The palace stored small, curated memory atoms (behavior rules and knowledge notes)
//! with an SM2 review schedule, plus entity triples. GS Wiki already stores the same
//! primitives: assertions for content, `canonical_memory_state` for the schedule, and
//! relation assertions for triples. This importer migrates all three so the bridge can
//! replace the palace lifecycle without losing memory or review state.
//!
//! Identity is deterministic: the same palace row maps to the same knowledge id, and the
//! content hash gates updates, so re-running the import is idempotent. The legacy row id
//! is recorded in `legacy_node_map` (`importer = dual_palace_v1`) for traceability.

use crate::{CanonicalEngine, CommandControl, EngineError, Result, Store};
use chrono::{DateTime, NaiveDateTime, Utc};
use gswiki_domain::{
    AssertionForm, AssertionPayload, CanonicalPayload, KnowledgeId, ParticipantTarget,
    RelationPayload, RoleParticipant, ValidInterval,
};
use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const IMPORTER: &str = "dual_palace_v1";

#[derive(Debug, Clone, Default, Serialize)]
pub struct PalaceImportReport {
    pub dry_run: bool,
    pub behavior_atoms: u64,
    pub knowledge_atoms: u64,
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub states_seeded: u64,
    pub entity_objects: u64,
    pub relations: u64,
    pub relations_unchanged: u64,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone)]
struct Atom {
    kind: &'static str,
    external_id: String,
    content: String,
    ease: f64,
    interval: i64,
    repetitions: i64,
    last_reviewed: Option<String>,
    next_review: Option<String>,
}

#[derive(Debug, Clone)]
struct Triple {
    external_id: String,
    subject: String,
    predicate: String,
    object: String,
}

fn hash_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn deterministic_id(key: &str) -> Result<KnowledgeId> {
    KnowledgeId::from_value(format!("kno_{}", &hash_hex(key)[..24]))
        .map_err(EngineError::InvalidData)
}

/// Normalize a palace timestamp (SQLite `YYYY-MM-DD HH:MM:SS` or RFC3339) to RFC3339.
fn normalize_time(value: &str) -> Option<String> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc).to_rfc3339());
    }
    let naive = NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).to_rfc3339())
}

/// Criticality in the palace content drives initial importance.
fn importance(content: &str) -> f64 {
    for (marker, value) in [
        ("criticality: HIGH", 0.9),
        ("criticality: MEDIUM", 0.6),
        ("criticality: LOW", 0.3),
    ] {
        if content.contains(marker) {
            return value;
        }
    }
    0.5
}

fn read_atoms(source: &Connection, table: &str, kind: &'static str) -> Result<Vec<Atom>> {
    let sql = format!(
        "SELECT id, content, ease, interval, repetitions, last_reviewed, next_review
         FROM {table} ORDER BY id"
    );
    let mut statement = source.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok(Atom {
            kind,
            external_id: row.get(0)?,
            content: row.get(1)?,
            ease: row.get::<_, Option<f64>>(2)?.unwrap_or(2.5),
            interval: row.get::<_, Option<i64>>(3)?.unwrap_or(1),
            repetitions: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            last_reviewed: row.get(5)?,
            next_review: row.get(6)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn read_triples(source: &Connection) -> Result<Vec<Triple>> {
    let mut statement = source
        .prepare("SELECT id, from_entity, relation_type, to_entity FROM relations ORDER BY id")?;
    let rows = statement.query_map([], |row| {
        Ok(Triple {
            external_id: row.get::<_, i64>(0)?.to_string(),
            subject: row.get(1)?,
            predicate: row.get(2)?,
            object: row.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn seed_state(store: &Store, id: &KnowledgeId, atom: &Atom) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let due_at = atom
        .next_review
        .as_deref()
        .and_then(normalize_time)
        .unwrap_or_else(|| now.clone());
    let last_reviewed_at = atom.last_reviewed.as_deref().and_then(normalize_time);
    store.connection().execute(
        "INSERT INTO canonical_memory_state(
            knowledge_id,ease,interval_days,repetitions,due_at,last_reviewed_at,last_quality,
            importance,review_count,access_count,last_accessed_at,created_at,updated_at
         ) VALUES (?1,?2,?3,?4,?5,?6,NULL,?7,?8,0,NULL,?9,?9)
         ON CONFLICT(knowledge_id) DO UPDATE SET
            ease=excluded.ease,interval_days=excluded.interval_days,
            repetitions=excluded.repetitions,due_at=excluded.due_at,
            last_reviewed_at=excluded.last_reviewed_at,importance=excluded.importance,
            review_count=excluded.review_count,updated_at=excluded.updated_at",
        params![
            id.as_str(),
            atom.ease.max(1.3),
            atom.interval.max(1),
            atom.repetitions.max(0),
            due_at,
            last_reviewed_at,
            importance(&atom.content),
            atom.repetitions.max(0),
            now
        ],
    )?;
    Ok(())
}

fn record_mapping(store: &Store, external_id: &str, id: &KnowledgeId, now: &str) -> Result<()> {
    store.connection().execute(
        "INSERT INTO legacy_node_map(importer, external_id, knowledge_id, normalization_status, updated_at)
         VALUES (?1,?2,?3,'migrated',?4)
         ON CONFLICT(importer, external_id) DO UPDATE SET
            knowledge_id=excluded.knowledge_id, normalization_status='migrated',
            updated_at=excluded.updated_at",
        params![IMPORTER, external_id, id.as_str(), now],
    )?;
    Ok(())
}

/// Import palace atoms (with SM2 state), entity concepts and relation triples.
///
/// `dry_run` reads and classifies but writes nothing.
pub fn import_palace(
    store: &mut Store,
    source: impl AsRef<Path>,
    dry_run: bool,
) -> Result<PalaceImportReport> {
    let source = source.as_ref();
    let source_canonical = std::fs::canonicalize(source)?;
    let destination_canonical = std::fs::canonicalize(store.db_path())?;
    if source_canonical == destination_canonical {
        return Err(EngineError::InvalidData(
            "palace source and destination must be different databases".into(),
        ));
    }
    let source_db = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source_db.execute_batch("PRAGMA query_only = ON;")?;
    let behavior = read_atoms(&source_db, "behavior_palace", "behavior")?;
    let knowledge = read_atoms(&source_db, "knowledge_palace", "knowledge")?;
    let triples = read_triples(&source_db)?;

    let mut report = PalaceImportReport {
        dry_run,
        behavior_atoms: behavior.len() as u64,
        knowledge_atoms: knowledge.len() as u64,
        ..Default::default()
    };
    let now = Utc::now().to_rfc3339();
    for atom in behavior.iter().chain(knowledge.iter()) {
        let key = format!("palace:{}:{}", atom.kind, atom.external_id);
        let id = match deterministic_id(&key) {
            Ok(id) => id,
            Err(error) => {
                report.failed.push(format!("{key}: {error}"));
                continue;
            }
        };
        let claim_text = atom.content.trim().to_owned();
        let payload = CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Claim,
            claim_text: Some(claim_text.clone()),
            relation: None,
            valid: ValidInterval::unknown(),
        });
        let existing = CanonicalEngine::new(store).load(&id).ok();
        let unchanged = existing
            .as_ref()
            .map(|object| object.payload == payload)
            .unwrap_or(false);
        if unchanged {
            report.unchanged += 1;
        } else if existing.is_none() {
            report.inserted += 1;
        } else {
            report.updated += 1;
        }
        if dry_run {
            report.states_seeded += 1;
            continue;
        }
        if !unchanged {
            let expected = existing.and_then(|object| object.head_revision);
            let control = CommandControl::new(
                "palace-import",
                "publish",
                &hash_hex(&format!("{key}:{claim_text}")),
            );
            if let Err(error) =
                CanonicalEngine::new(store).publish(id.clone(), payload, expected, control)
            {
                report.failed.push(format!("{key}: {error}"));
                continue;
            }
        }
        if let Err(error) = seed_state(store, &id, atom) {
            report.failed.push(format!("{key}: state: {error}"));
            continue;
        }
        if let Err(error) = record_mapping(store, &key, &id, &now) {
            report.failed.push(format!("{key}: mapping: {error}"));
            continue;
        }
        report.states_seeded += 1;
    }

    // Entity names become concept objects so triples can be canonical relations.
    let mut entity_ids = std::collections::HashMap::new();
    let mut entity_names: Vec<String> = triples
        .iter()
        .flat_map(|triple| [triple.subject.clone(), triple.object.clone()])
        .collect();
    entity_names.sort();
    entity_names.dedup();
    for name in &entity_names {
        let key = format!("palace:entity:{name}");
        let id = deterministic_id(&key)?;
        let payload = CanonicalPayload::Concept {
            name: name.clone(),
            aliases: Vec::new(),
            summary: "记忆宫殿关系实体".into(),
        };
        let existing = CanonicalEngine::new(store).load(&id).ok();
        let unchanged = existing
            .as_ref()
            .map(|object| object.payload == payload)
            .unwrap_or(false);
        if dry_run && !unchanged {
            report.entity_objects += 1;
        }
        if !dry_run && !unchanged {
            let expected = existing.and_then(|object| object.head_revision);
            let control = CommandControl::new("palace-import", "entity", &hash_hex(&key));
            if let Err(error) =
                CanonicalEngine::new(store).publish(id.clone(), payload, expected, control)
            {
                report.failed.push(format!("{key}: {error}"));
                continue;
            }
            report.entity_objects += 1;
        }
        entity_ids.insert(name.clone(), id);
    }

    for triple in &triples {
        let key = format!("palace:relation:{}", triple.external_id);
        let (Some(subject), Some(object)) = (
            entity_ids.get(&triple.subject),
            entity_ids.get(&triple.object),
        ) else {
            report
                .failed
                .push(format!("{key}: endpoint entity missing"));
            continue;
        };
        let id = deterministic_id(&key)?;
        let payload = CanonicalPayload::Assertion(AssertionPayload {
            form: AssertionForm::Relation,
            claim_text: None,
            relation: Some(RelationPayload {
                predicate_id: triple.predicate.clone(),
                participants: vec![
                    RoleParticipant {
                        role_id: "subject".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: subject.clone(),
                            basis_revision: None,
                        },
                    },
                    RoleParticipant {
                        role_id: "object".into(),
                        ordinal: 0,
                        target: ParticipantTarget::Knowledge {
                            id: object.clone(),
                            basis_revision: None,
                        },
                    },
                ],
                strength: None,
                distribution: None,
            }),
            valid: ValidInterval::unknown(),
        });
        let existing = CanonicalEngine::new(store).load(&id).ok();
        let unchanged = existing
            .as_ref()
            .map(|object| object.payload == payload)
            .unwrap_or(false);
        if unchanged {
            report.relations_unchanged += 1;
            continue;
        }
        if dry_run {
            report.relations += 1;
            continue;
        }
        let expected = existing.and_then(|object| object.head_revision);
        let control = CommandControl::new("palace-import", "relation", &hash_hex(&key));
        if let Err(error) = CanonicalEngine::new(store).publish(id, payload, expected, control) {
            report.failed.push(format!("{key}: {error}"));
            continue;
        }
        record_mapping(store, &key, &deterministic_id(&key)?, &now)?;
        report.relations += 1;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use tempfile::tempdir;

    fn palace(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE behavior_palace (id TEXT PRIMARY KEY, content TEXT NOT NULL, tags TEXT,
                ease REAL DEFAULT 2.5, interval INTEGER DEFAULT 1, repetitions INTEGER DEFAULT 0,
                last_reviewed TEXT, next_review TEXT, created_at TEXT DEFAULT (datetime('now')));
             CREATE TABLE knowledge_palace (id TEXT PRIMARY KEY, content TEXT NOT NULL, tags TEXT,
                ease REAL DEFAULT 2.5, interval INTEGER DEFAULT 1, repetitions INTEGER DEFAULT 0,
                last_reviewed TEXT, next_review TEXT, created_at TEXT DEFAULT (datetime('now')));
             CREATE TABLE relations (id INTEGER PRIMARY KEY AUTOINCREMENT, from_entity TEXT NOT NULL,
                to_entity TEXT NOT NULL, relation_type TEXT NOT NULL, memory_id TEXT,
                created_at TEXT DEFAULT (datetime('now')));",
        )
        .unwrap();
        db.execute(
            "INSERT INTO behavior_palace(id,content,ease,interval,repetitions,next_review)
             VALUES('b1','[context]\ncriticality: HIGH\ndomain: workflow\n---\nname: Prefer compact\n---\nAsk before compacting.',2.3,6,2,'2026-01-02 03:04:05')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO knowledge_palace(id,content,next_review) VALUES('k1','A fact about Rust ownership.',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO relations(from_entity,to_entity,relation_type) VALUES('Rust','ownership','has_concept')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn imports_atoms_states_and_relations_idempotently() {
        let source = tempdir().unwrap();
        let destination = tempdir().unwrap();
        let source_path = source.path().join("palace.db");
        palace(&source_path);
        let mut store = Store::open(destination.path()).unwrap();
        let report = import_palace(&mut store, &source_path, false).unwrap();
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!((report.behavior_atoms, report.knowledge_atoms), (1, 1));
        assert_eq!(report.inserted, 2);
        assert_eq!(report.states_seeded, 2);
        assert_eq!(report.relations, 1);
        // SM2 state came across, including the due date.
        let id = deterministic_id("palace:behavior:b1").unwrap();
        let state = crate::MemoryService::new(&store)
            .state(&id)
            .unwrap()
            .unwrap();
        assert!((state.ease - 2.3).abs() < 1e-9);
        assert_eq!(state.interval_days, 6);
        assert_eq!(state.review_count, 2);
        assert!(state.due_at.starts_with("2026-01-02"));
        // Re-running is a no-op.
        let again = import_palace(&mut store, &source_path, false).unwrap();
        assert_eq!(again.inserted, 0);
        assert_eq!(again.updated, 0);
        assert_eq!(again.unchanged, 2);
        assert_eq!(again.relations, 0);
        assert_eq!(again.relations_unchanged, 1);
    }

    #[test]
    fn dry_run_writes_nothing() {
        let source = tempdir().unwrap();
        let destination = tempdir().unwrap();
        let source_path = source.path().join("palace.db");
        palace(&source_path);
        let mut store = Store::open(destination.path()).unwrap();
        let report = import_palace(&mut store, &source_path, true).unwrap();
        assert_eq!(report.inserted, 2);
        let objects: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM knowledge_object", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(objects, 0);
        let states: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_memory_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(states, 0);
    }
}
