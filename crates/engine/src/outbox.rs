//! Incremental index updates via outbox events.
//! Instead of full rebuild on every commit, applies per-event changes to the search index.

use crate::{EngineError, Result, Store};
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

#[derive(Debug)]
pub struct OutboxWorker<'a> {
    store: &'a Store,
}

/// Maximum delivery attempts before an event is parked as dead instead of retried
/// forever. Parked events stay in the table so an operator can see what was lost.
pub const MAX_ATTEMPTS: i64 = 8;
/// Default drain size. Bounded so a single request never spends unbounded time catching up.
pub const DRAIN_BATCH: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct OutboxStats {
    pub processed: u64,
    pub pending: u64,
    pub dead: u64,
    pub failed: u64,
    /// Canonical commit the derived projections now reflect.
    pub watermark: u64,
}

/// Health view for the HTTP surface: what the projections have consumed, and what is
/// still waiting (or permanently stuck).
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxHealth {
    pub pending: u64,
    pub dead: u64,
    pub retrying: u64,
    pub watermark: u64,
    pub canonical_commit: u64,
}

impl<'a> OutboxWorker<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Drain with the default bound.
    pub fn process_pending(&self) -> Result<OutboxStats> {
        self.process_pending_bounded(DRAIN_BATCH)
    }

    /// Apply pending events, at least once.
    ///
    /// A failed event is *not* marked processed: it keeps its error, retries with backoff,
    /// and is parked as dead after `MAX_ATTEMPTS`. The previous implementation marked
    /// failures processed ("don't retry indefinitely"), which silently dropped index
    /// updates; the only reason it looked harmless was that every publish also caused a
    /// full rebuild, which this change removes.
    pub fn process_pending_bounded(&self, limit: usize) -> Result<OutboxStats> {
        let mut stats = OutboxStats {
            processed: 0,
            pending: 0,
            dead: 0,
            failed: 0,
            watermark: 0,
        };
        let now = Utc::now();
        for (event_id, event_kind, payload_json) in self.pending_events(limit)? {
            match self.process_event(&event_kind, &payload_json) {
                Ok(()) => {
                    self.mark_processed(&event_id)?;
                    stats.processed += 1;
                }
                Err(error) => {
                    stats.failed += 1;
                    self.record_failure(&event_id, &error, now)?;
                }
            }
        }
        stats.watermark = self.advance_watermark()?;
        stats.pending = self.count("processed_at IS NULL AND dead_at IS NULL")?;
        stats.dead = self.count("dead_at IS NOT NULL")?;
        Ok(stats)
    }

    /// Pending / dead / watermark snapshot for health and CLI.
    pub fn health(&self) -> Result<OutboxHealth> {
        let pending = self.count("processed_at IS NULL AND dead_at IS NULL")?;
        let dead = self.count("dead_at IS NOT NULL")?;
        let retrying: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM outbox
             WHERE processed_at IS NULL AND dead_at IS NULL AND attempts > 0",
            [],
            |row| row.get(0),
        )?;
        let canonical_commit: i64 = self.store.connection().query_row(
            "SELECT COALESCE(MAX(commit_seq),0) FROM canonical_commit",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(OutboxHealth {
            pending,
            dead,
            retrying: retrying.max(0) as u64,
            watermark: self.watermark()?,
            canonical_commit: canonical_commit.max(0) as u64,
        })
    }

    /// Declare every unapplied event reflected by a full rebuild.
    ///
    /// A full rebuild reads Canonical directly, so events older than the rebuild are
    /// already incorporated. Draining a six-figure import backlog event by event is pure
    /// waste (and previously made the first search after seeding take minutes).
    pub fn mark_all_applied(&self) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.store.connection().execute(
            "UPDATE outbox SET processed_at=?1
             WHERE processed_at IS NULL AND dead_at IS NULL",
            [now],
        )?;
        self.advance_watermark()?;
        Ok(())
    }

    /// The canonical commit the derived state reflects.
    pub fn watermark(&self) -> Result<u64> {
        let value: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT derived_from_commit FROM projection_state WHERE projection='search_index'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.unwrap_or(0).max(0) as u64)
    }

    fn count(&self, condition: &str) -> Result<u64> {
        let sql = format!("SELECT COUNT(*) FROM outbox WHERE {condition}");
        let count: i64 = self
            .store
            .connection()
            .query_row(&sql, [], |row| row.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Events that are due now: pending, not dead, and past their retry time.
    fn pending_events(&self, limit: usize) -> Result<Vec<(String, String, String)>> {
        let mut statement = self.store.connection().prepare(
            "SELECT event_id, event_kind, payload_json FROM outbox
             WHERE processed_at IS NULL AND dead_at IS NULL
               AND (next_retry_at IS NULL OR next_retry_at <= ?1)
             ORDER BY created_at LIMIT ?2",
        )?;
        let rows = statement.query_map(params![Utc::now().to_rfc3339(), limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    fn process_event(&self, event_kind: &str, payload_json: &str) -> Result<()> {
        let payload: Value = serde_json::from_str(payload_json)?;
        match event_kind {
            "canonical.publish" => self.index_publish(&payload),
            "canonical.merge" => self.index_merge(&payload),
            "canonical.split_prepare" | "canonical.split_finalize" => self.index_split(&payload),
            "canonical.prune" => self.index_prune(&payload),
            "canonical.topic_parent" | "canonical.topic_member" => Ok(()), // search unaffected
            // Unknown kinds are an error, not a silent success: a new event type that the
            // worker cannot apply must surface as a retry/dead letter, not as a lost update.
            other => Err(EngineError::InvalidData(format!(
                "unknown outbox event kind {other}"
            ))),
        }
    }

    /// Record a failed attempt and schedule the retry with exponential backoff.
    fn record_failure(
        &self,
        event_id: &str,
        error: &EngineError,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let message = error.to_string();
        let message = if message.chars().count() > 500 {
            message.chars().take(500).collect()
        } else {
            message
        };
        self.store.connection().execute(
            "UPDATE outbox
             SET attempts = attempts + 1,
                 last_error = ?2,
                 next_retry_at = ?3,
                 dead_at = CASE WHEN attempts + 1 >= ?4 THEN ?3 ELSE dead_at END
             WHERE event_id = ?1",
            params![
                event_id,
                message,
                (now + chrono::Duration::minutes(1)).to_rfc3339(),
                MAX_ATTEMPTS
            ],
        )?;
        eprintln!("outbox event {event_id} failed (attempt recorded): {error}");
        Ok(())
    }

    /// Advance the projection watermark to the highest commit that is fully applied.
    ///
    /// If any event for a commit is still pending or dead, the watermark stays just below
    /// it: readers can then say "stale by N commits" instead of serving unknown-age data
    /// as if it were current.
    fn advance_watermark(&self) -> Result<u64> {
        // Two partial-index scans beat one full table scan with json_extract; the
        // unapplied backlog can be six figures on an imported database.
        let pending_min: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT MIN(commit_seq) FROM outbox
                 WHERE processed_at IS NULL AND dead_at IS NULL AND commit_seq IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let dead_min: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT MIN(commit_seq) FROM outbox
                 WHERE dead_at IS NOT NULL AND commit_seq IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let blocked_min = match (pending_min, dead_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (value, None) | (None, value) => value,
        };
        let canonical: i64 = self.store.connection().query_row(
            "SELECT COALESCE(MAX(commit_seq),0) FROM canonical_commit",
            [],
            |row| row.get(0),
        )?;
        let watermark = match blocked_min {
            Some(minimum) => (minimum - 1).max(0),
            None => canonical.max(0),
        };
        let now = Utc::now().to_rfc3339();
        self.store.connection().execute(
            "INSERT INTO projection_state(projection,derived_from_commit,computed_at)
             VALUES ('search_index',?1,?2)
             ON CONFLICT(projection) DO UPDATE SET
                derived_from_commit=excluded.derived_from_commit,
                computed_at=excluded.computed_at",
            params![watermark, now],
        )?;
        self.store.connection().execute(
            "INSERT INTO canonical_search_meta(key,value) VALUES ('index_commit',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [watermark.to_string()],
        )?;
        Ok(watermark.max(0) as u64)
    }

    fn index_publish(&self, payload: &Value) -> Result<()> {
        let affected = payload["affected_objects"]
            .as_array()
            .ok_or_else(|| EngineError::InvalidData("missing affected_objects".into()))?;
        let commit_seq = payload["commit_seq"].as_i64().unwrap_or(0);
        for id_value in affected {
            let knowledge_id = id_value
                .as_str()
                .ok_or_else(|| EngineError::InvalidData("invalid affected id".into()))?;
            // Derivation lives in the search module so the incremental path and the full
            // rebuild cannot disagree about title or summary.
            crate::search::index_object(self.store, knowledge_id, commit_seq)?;
        }
        Ok(())
    }

    fn index_merge(&self, payload: &Value) -> Result<()> {
        let merged_id = payload["affected_objects"]
            .as_array()
            .and_then(|a| a.get(1))
            .and_then(|v| v.as_str())
            .ok_or_else(|| EngineError::InvalidData("missing merged id".into()))?;
        // Remove merged object from search index
        self.store.connection().execute(
            "DELETE FROM canonical_search_document WHERE knowledge_id = ?1",
            [merged_id],
        )?;
        self.store.connection().execute(
            "DELETE FROM canonical_search_fts WHERE knowledge_id = ?1",
            [merged_id],
        )?;
        self.store.connection().execute(
            "DELETE FROM canonical_search_vector WHERE knowledge_id = ?1",
            [merged_id],
        )?;
        Ok(())
    }

    fn index_split(&self, payload: &Value) -> Result<()> {
        let original_id = payload["affected_objects"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .ok_or_else(|| EngineError::InvalidData("missing original id".into()))?;
        // On split, the original is no longer active; children are indexed via their own publish events
        self.store.connection().execute(
            "DELETE FROM canonical_search_document WHERE knowledge_id = ?1",
            [original_id],
        )?;
        self.store.connection().execute(
            "DELETE FROM canonical_search_fts WHERE knowledge_id = ?1",
            [original_id],
        )?;
        Ok(())
    }

    fn index_prune(&self, payload: &Value) -> Result<()> {
        let knowledge_id = payload["affected_objects"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .ok_or_else(|| EngineError::InvalidData("missing knowledge_id".into()))?;
        self.store.connection().execute(
            "DELETE FROM canonical_search_document WHERE knowledge_id = ?1",
            [knowledge_id],
        )?;
        self.store.connection().execute(
            "DELETE FROM canonical_search_fts WHERE knowledge_id = ?1",
            [knowledge_id],
        )?;
        Ok(())
    }

    fn mark_processed(&self, event_id: &str) -> Result<()> {
        self.store.connection().execute(
            "UPDATE outbox SET processed_at = ?2 WHERE event_id = ?1",
            params![event_id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }
}

/// Current watermark of every recorded projection, for health/diagnostics.
/// Record how far a derived projection has been computed.
///
/// `search_index` advances with the outbox, but relation dimensions, domains and claim
/// state are recomputed on demand. Without a row here a reader cannot tell "this object
/// has no domain" from "domains were never derived" (audit DATA-3).
pub fn record_projection(store: &Store, projection: &str) -> Result<u64> {
    let commit: i64 = store.connection().query_row(
        "SELECT COALESCE(MAX(commit_seq), 0) FROM canonical_commit",
        [],
        |row| row.get(0),
    )?;
    store.connection().execute(
        "INSERT INTO projection_state(projection, derived_from_commit, computed_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(projection) DO UPDATE SET
            derived_from_commit = excluded.derived_from_commit,
            computed_at = excluded.computed_at",
        rusqlite::params![projection, commit, Utc::now().to_rfc3339()],
    )?;
    Ok(commit as u64)
}

pub fn projection_state(store: &Store) -> Result<Vec<serde_json::Value>> {
    let mut statement = store.connection().prepare(
        "SELECT projection, derived_from_commit, computed_at FROM projection_state
         ORDER BY projection",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(serde_json::json!({
            "projection": row.get::<_, String>(0)?,
            "derived_from_commit": row.get::<_, i64>(1)?,
            "computed_at": row.get::<_, String>(2)?,
        }))
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    fn publish_fixture(store: &mut Store, name: &str, operation: &str) -> KnowledgeId {
        let knowledge_id = KnowledgeId::new();
        CanonicalEngine::new(store)
            .publish(
                knowledge_id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: format!("{name} summary"),
                },
                None,
                CommandControl::new("outbox-test", "publish", operation),
            )
            .unwrap();
        knowledge_id
    }

    #[test]
    fn outbox_processes_publish_incrementally() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let knowledge_id = publish_fixture(&mut store, "Outbox Test", "outbox-1");
        let worker = OutboxWorker::new(&store);
        let stats = worker.process_pending().unwrap();
        assert_eq!(stats.failed, 0);
        assert_eq!(stats.dead, 0);
        assert!(stats.processed > 0);
        let count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM canonical_search_document WHERE knowledge_id = ?1",
                [knowledge_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        // The projection watermark is a fact after draining, not an inference.
        let canonical: i64 = store
            .connection()
            .query_row("SELECT MAX(commit_seq) FROM canonical_commit", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(worker.watermark().unwrap(), canonical as u64);
    }

    #[test]
    fn merge_removes_document_fts_and_vector_projections() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let survivor = publish_fixture(&mut store, "Survivor", "merge-survivor");
        let merged = publish_fixture(&mut store, "Merged", "merge-duplicate");
        let worker = OutboxWorker::new(&store);
        worker.process_pending().unwrap();
        let revision: String = store
            .connection()
            .query_row(
                "SELECT head_revision FROM knowledge_object WHERE knowledge_id=?1",
                [merged.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_search_vector(
                knowledge_id,revision_id,model,dim,embedding,content_hash,commit_seq,created_at
             ) VALUES (?1,?2,'test',1,x'00000000','hash',0,'2026-01-01T00:00:00Z')",
                [merged.as_str(), revision.as_str()],
            )
            .unwrap();

        worker
            .index_merge(&serde_json::json!({
                "affected_objects": [survivor.as_str(), merged.as_str()]
            }))
            .unwrap();

        for table in [
            "canonical_search_document",
            "canonical_search_fts",
            "canonical_search_vector",
        ] {
            let count: i64 = store
                .connection()
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE knowledge_id=?1"),
                    [merged.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "{table} still contains merged object");
        }
    }

    #[test]
    fn failed_events_retry_then_become_dead_letters() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO outbox(event_id, event_kind, payload_json)
                 VALUES ('evt-unknown','canonical.unknown','{\"commit_seq\":1}')",
                [],
            )
            .unwrap();
        let worker = OutboxWorker::new(&store);
        // Retry immediately: a failed event is never marked processed, it keeps a record.
        let first = worker.process_pending().unwrap();
        assert_eq!(first.failed, 1);
        assert_eq!(first.pending, 1);
        let attempts: i64 = store
            .connection()
            .query_row(
                "SELECT attempts FROM outbox WHERE event_id='evt-unknown'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(store
            .connection()
            .query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM outbox WHERE event_id='evt-unknown' AND last_error IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap()
            > 0);
        // Force the retry window open until the attempt cap parks it.
        for _ in 0..MAX_ATTEMPTS {
            store
                .connection()
                .execute(
                    "UPDATE outbox SET next_retry_at=NULL WHERE event_id='evt-unknown'",
                    [],
                )
                .unwrap();
            worker.process_pending().unwrap();
        }
        let dead: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE event_id='evt-unknown' AND dead_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            dead, 1,
            "a permanent failure must be visible as a dead letter"
        );
        let health = worker.health().unwrap();
        assert_eq!(health.dead, 1);
        assert_eq!(health.pending, 0);
    }

    #[test]
    fn the_watermark_stops_below_an_unapplied_commit() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        publish_fixture(&mut store, "Watermark One", "watermark-1");
        publish_fixture(&mut store, "Watermark Two", "watermark-2");
        let worker = OutboxWorker::new(&store);
        worker.process_pending().unwrap();
        let canonical: i64 = store
            .connection()
            .query_row("SELECT MAX(commit_seq) FROM canonical_commit", [], |row| {
                row.get(0)
            })
            .unwrap();
        // A pending event for the latest commit must hold the watermark one step back.
        store
            .connection()
            .execute(
                "INSERT INTO outbox(event_id, event_kind, payload_json, commit_seq)
                 VALUES ('evt-block','canonical.topic_parent',?1,?2)",
                rusqlite::params![format!("{{\"commit_seq\":{canonical}}}"), canonical],
            )
            .unwrap();
        // topic_parent applies successfully, so block with an unknown kind instead.
        store
            .connection()
            .execute(
                "UPDATE outbox SET event_kind='canonical.unknown' WHERE event_id='evt-block'",
                [],
            )
            .unwrap();
        let _ = worker.process_pending();
        assert_eq!(worker.watermark().unwrap(), (canonical - 1).max(0) as u64);
    }
}
