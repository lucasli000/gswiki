//! [修改内容→影响范围→验证方式]
//! 向量检索增加按 (db, model, dim, G, meta) 失效的连续内存矩阵缓存与 O(N) top-k 部分选择。
//! 仅改本文件向量索引与测试路径；位等比对、缓存失效/并发单测与 bench_vector_matrix_cache 验证。
//!
//! Vector embeddings for semantic recall.
//!
//! One vector per knowledge object. Assertions are represented by their reading
//! projection; concepts and topics by name, aliases and summary. Before this
//! every object except assertions was unembedded (2.6% coverage), which is why
//! mining pair hints never carried a semantic score.
//!
//! Embedding is expensive and the endpoint is often a CPU-only local server, so
//! the pipeline is split in three resumable stages:
//!
//! 1. `rebuild_units` records the text each object should be embedded from.
//! 2. `pending_units` finds what still needs embedding (missing or changed text).
//! 3. `backfill` embeds a bounded slice and returns; callers repeat until zero.
//!
//! That keeps a full-corpus backfill interruptible instead of a multi-hour
//! request that either times out or leaves a half-built index.

use crate::{EngineError, Result, Store};
use gswiki_domain::{ContentHash, KnowledgeId, RevisionId};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Maximum objects embedded per `backfill` call. The provider batches
/// internally; this bounds how much work one request performs.
pub const BACKFILL_CHUNK: usize = 256;

/// The text an object is embedded from.
#[derive(Debug, Clone)]
pub struct VectorUnit {
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub unit_kind: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorCandidate {
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    pub score: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct BackfillProgress {
    pub embedded: u64,
    pub remaining: u64,
}

pub struct VectorIndex<'a> {
    store: &'a Store,
}

/// Connection-local staging needs no main-schema migration and disappears on a
/// real process crash, leaving the last committed active generation untouched.
const STAGING_TABLE: &str = "temp.canonical_search_vector_staging";

/// SQL fragment selecting unit rows that still represent the object's active head.
const TARGET_UNITS_JOIN: &str = "JOIN knowledge_object ko ON ko.knowledge_id=u.knowledge_id
     AND ko.head_revision=u.revision_id AND ko.state='active'";

const ALL_UNITS_STALE_MESSAGE: &str =
    "canonical vector units have no current active head; run rebuild_units before activating vectors";

/// Exact active-head admission SQL shared by the cached matrix loader and the uncached scan.
const SEARCH_VECTOR_SQL: &str = "SELECT v.knowledge_id,v.revision_id,v.embedding
     FROM canonical_search_vector v
     JOIN knowledge_object ko ON ko.knowledge_id=v.knowledge_id
       AND ko.head_revision=v.revision_id AND ko.state='active'
     JOIN canonical_vector_unit u ON u.knowledge_id=v.knowledge_id
       AND u.revision_id=v.revision_id AND u.content_hash=v.content_hash
     JOIN canonical_search_meta active_model
       ON active_model.key='vector_model' AND active_model.value=?1
     JOIN canonical_search_meta active_dim
       ON active_dim.key='vector_dim' AND active_dim.value=CAST(?2 AS TEXT)
     JOIN canonical_search_meta active_state
       ON active_state.key='vector_state' AND active_state.value='ready'
     WHERE v.model=?1 AND v.dim=?2";

/// Above this many active rows the matrix falls back to the uncached SQL scan so memory stays bounded.
const MAX_CACHED_VECTOR_ROWS: usize = 200_000;
/// Global cap on distinct (db, model, dim) matrix slots across all databases in one process.
const MAX_MATRIX_CACHE_SLOTS: usize = 32;

fn ensure_staging_table(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS canonical_search_vector_staging (
             knowledge_id TEXT PRIMARY KEY,
             revision_id TEXT NOT NULL,
             model TEXT NOT NULL,
             dim INTEGER NOT NULL,
             embedding BLOB NOT NULL,
             content_hash TEXT NOT NULL,
             commit_seq INTEGER NOT NULL,
             created_at TEXT NOT NULL
         );",
    )?;
    Ok(())
}

fn validate_vector_values(values: &[f32], expected_dim: usize, subject: &str) -> Result<()> {
    if values.len() != expected_dim {
        return Err(EngineError::InvalidData(format!(
            "{subject} dimension {} does not match expected dimension {expected_dim}",
            values.len()
        )));
    }
    if values.iter().any(|value| !value.is_finite()) {
        return Err(EngineError::InvalidData(format!(
            "{subject} contains NaN or infinite values"
        )));
    }
    Ok(())
}

impl<'a> VectorIndex<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Collect the text that should represent each knowledge object.
    pub fn collect_units(&self) -> Result<Vec<VectorUnit>> {
        collect_units_on(self.store.connection())
    }
}

/// Connection-level `VectorIndex::collect_units` so read-only callers holding only
/// `&Connection` reuse the exact same admission rules (including shell exclusion).
pub fn collect_units_on(connection: &Connection) -> Result<Vec<VectorUnit>> {
    let mut units = Vec::new();
    collect_assertion_units(connection, &mut units)?;
    collect_named_units(connection, &mut units)?;
    Ok(units)
}

fn collect_assertion_units(connection: &Connection, units: &mut Vec<VectorUnit>) -> Result<()> {
    let mut statement = connection.prepare(
        "SELECT ko.knowledge_id, ko.head_revision,
                    COALESCE(
                        (SELECT d.title || char(10) || s.content
                         FROM canonical_document_section s
                         JOIN canonical_document d ON d.document_id = s.document_id
                         WHERE s.knowledge_id = ko.knowledge_id
                         ORDER BY LENGTH(s.content) DESC LIMIT 1),
                        json_extract(kr.payload_json,'$.value.claim_text')
                    ) AS text
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind='assertion'",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (knowledge_id, revision_id, text) = row?;
        let (Some(revision_id), Some(text)) = (revision_id, text) else {
            continue;
        };
        let text = text.trim();
        if text.chars().count() < 20 {
            continue;
        }
        units.push(VectorUnit {
            knowledge_id: KnowledgeId::from_value(knowledge_id)
                .map_err(EngineError::InvalidData)?,
            revision_id: RevisionId::from_value(revision_id).map_err(EngineError::InvalidData)?,
            unit_kind: "assertion".into(),
            text: text.to_owned(),
        });
    }
    Ok(())
}

fn collect_named_units(connection: &Connection, units: &mut Vec<VectorUnit>) -> Result<()> {
    let mut statement = connection.prepare(
        "SELECT ko.knowledge_id, ko.head_revision, ko.kind,
                    json_extract(kr.payload_json,'$.value.name'),
                    json_extract(kr.payload_json,'$.value.summary'),
                    json_extract(kr.payload_json,'$.value.description'),
                    json_extract(kr.payload_json,'$.value.aliases')
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active' AND ko.kind IN ('concept','topic')",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
        ))
    })?;
    for row in rows {
        let (knowledge_id, revision_id, kind, name, summary, description, aliases) = row?;
        let Some(revision_id) = revision_id else {
            continue;
        };
        let name = name.unwrap_or_default();
        if name.trim().is_empty() {
            continue;
        }
        // 空壳 concept（只有名字与别名、无 summary/description 正文）不进向量单元：
        // 一个名词短语的嵌入几乎没有语义信息，与查询的相似度基本是噪声。
        // 线上实测它们占向量池 68%（17,014/25,135），稀释正文召回。
        // 这些 concept 的文档导航角色由 layout 关系与词法检索承担，不受影响；
        // 图扩展入口（graph_expand_fast）也不依赖向量。
        if kind == "concept" {
            let body_len = [summary.as_deref(), description.as_deref()]
                .into_iter()
                .flatten()
                .map(|s| s.trim().chars().count())
                .sum::<usize>();
            if body_len < 20 {
                continue;
            }
        }
        let mut parts: Vec<String> = vec![name.trim().to_owned()];
        if let Some(aliases) = aliases {
            if let Ok(list) = serde_json::from_str::<Vec<String>>(&aliases) {
                parts.extend(
                    list.into_iter()
                        .filter(|alias| !alias.trim().is_empty())
                        .take(8),
                );
            }
        }
        for text in [summary, description].into_iter().flatten() {
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_owned());
            }
        }
        units.push(VectorUnit {
            knowledge_id: KnowledgeId::from_value(knowledge_id)
                .map_err(EngineError::InvalidData)?,
            revision_id: RevisionId::from_value(revision_id).map_err(EngineError::InvalidData)?,
            unit_kind: kind,
            text: parts.join(" · "),
        });
    }
    Ok(())
}

impl<'a> VectorIndex<'a> {
    /// Persist the embedding text for every object.
    pub fn rebuild_units(&self) -> Result<u64> {
        let units = self.collect_units()?;
        let now = chrono::Utc::now().to_rfc3339();
        let existing = {
            let mut statement = self.store.connection().prepare(
                "SELECT knowledge_id,revision_id,unit_kind,text,content_hash
                 FROM canonical_vector_unit ORDER BY knowledge_id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ),
                ))
            })?;
            rows.collect::<std::result::Result<BTreeMap<_, _>, _>>()?
        };
        let desired: BTreeMap<String, (String, String, String, String)> = units
            .iter()
            .map(|unit| {
                (
                    unit.knowledge_id.as_str().to_owned(),
                    (
                        unit.revision_id.as_str().to_owned(),
                        unit.unit_kind.clone(),
                        unit.text.clone(),
                        ContentHash::from_bytes(unit.text.as_bytes())
                            .as_str()
                            .to_owned(),
                    ),
                )
            })
            .collect();
        let units_changed = existing != desired;
        let orphan_vectors: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_search_vector v
             LEFT JOIN canonical_vector_unit u USING(knowledge_id)
             WHERE u.knowledge_id IS NULL",
            [],
            |row| row.get(0),
        )?;
        if !units_changed && orphan_vectors == 0 {
            return Ok(units.len() as u64);
        }
        if units_changed {
            ensure_staging_table(self.store.connection())?;
        }
        let transaction = self.store.connection().unchecked_transaction()?;
        transaction.execute("DELETE FROM canonical_vector_unit", [])?;
        {
            let mut statement = transaction.prepare(
                "INSERT INTO canonical_vector_unit(
                    knowledge_id, revision_id, unit_kind, text, content_hash, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6)",
            )?;
            for unit in &units {
                statement.execute(rusqlite::params![
                    unit.knowledge_id.as_str(),
                    unit.revision_id.as_str(),
                    unit.unit_kind,
                    unit.text,
                    ContentHash::from_bytes(unit.text.as_bytes()).as_str(),
                    now
                ])?;
            }
        }
        // 向量池与单元表保持一致：单元被移除的对象（如空壳 concept），
        // 其历史向量必须同步清除，否则旧向量仍在语义通道里参与竞争。
        // 必须在单元重插之后执行——若在清空单元的瞬间执行，NOT IN 空集会误删全部向量。
        transaction.execute(
            "DELETE FROM canonical_search_vector
             WHERE knowledge_id NOT IN (SELECT knowledge_id FROM canonical_vector_unit)",
            [],
        )?;
        if units_changed {
            // A staged generation is valid only for the exact units it was built
            // from. Invisible staging is discarded without advancing G again.
            transaction.execute("DELETE FROM temp.canonical_search_vector_staging", [])?;
        }
        crate::retrieval::advance_retrieval_generation(&transaction)?;
        transaction.commit()?;
        Ok(units.len() as u64)
    }

    /// Objects with no vector, or whose embedding text changed.
    ///
    /// Topics sort first, then concepts, then assertions: a partial index is far
    /// more useful for mining when the short, definitional objects are covered.
    pub fn pending_units(&self, limit: usize) -> Result<Vec<VectorUnit>> {
        self.pending_units_from("canonical_search_vector", None, limit)
    }

    fn pending_units_from(
        &self,
        vector_table: &str,
        provider: Option<(&str, usize)>,
        limit: usize,
    ) -> Result<Vec<VectorUnit>> {
        let sql = format!(
            "SELECT u.knowledge_id,u.revision_id,u.unit_kind,u.text
             FROM canonical_vector_unit u
             {TARGET_UNITS_JOIN}
             LEFT JOIN {vector_table} v ON v.knowledge_id=u.knowledge_id
             WHERE v.knowledge_id IS NULL
                OR v.content_hash<>u.content_hash
                OR v.revision_id<>u.revision_id
                OR (?2=1 AND (v.model<>?3 OR v.dim<>?4))
             ORDER BY CASE u.unit_kind WHEN 'topic' THEN 0 WHEN 'concept' THEN 1 ELSE 2 END,
                      u.knowledge_id
             LIMIT ?1"
        );
        let mut statement = self.store.connection().prepare(&sql)?;
        let (match_provider, model, dim) = provider
            .map_or((0_i64, String::new(), 0_i64), |(model, dim)| {
                (1, model.to_owned(), dim as i64)
            });
        let rows = statement.query_map(
            rusqlite::params![limit as i64, match_provider, model, dim],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        let mut units = Vec::new();
        for row in rows {
            let (knowledge_id, revision_id, unit_kind, text) = row?;
            units.push(VectorUnit {
                knowledge_id: KnowledgeId::from_value(knowledge_id)
                    .map_err(EngineError::InvalidData)?,
                revision_id: RevisionId::from_value(revision_id)
                    .map_err(EngineError::InvalidData)?,
                unit_kind,
                text,
            });
        }
        Ok(units)
    }

    fn remaining_for(&self, vector_table: &str, model: &str, dim: usize) -> Result<u64> {
        let sql = format!(
            "SELECT COUNT(*) FROM canonical_vector_unit u
             {TARGET_UNITS_JOIN}
             LEFT JOIN {vector_table} v ON v.knowledge_id=u.knowledge_id
             WHERE v.knowledge_id IS NULL
                OR v.content_hash<>u.content_hash
                OR v.revision_id<>u.revision_id
                OR v.model<>?1 OR v.dim<>?2"
        );
        let remaining: i64 = self.store.connection().query_row(
            &sql,
            rusqlite::params![model, dim as i64],
            |row| row.get(0),
        )?;
        Ok(remaining.max(0) as u64)
    }

    fn requires_staging(&self, model: &str, dim: usize) -> Result<bool> {
        let active_vectors: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_search_vector",
            [],
            |row| row.get(0),
        )?;
        let active_model = meta_value_on(self.store.connection(), "vector_model")?;
        let active_dim = meta_value_on(self.store.connection(), "vector_dim")?
            .and_then(|value| value.parse::<usize>().ok());
        Ok(match (active_model, active_dim) {
            (Some(active_model), Some(active_dim)) => active_model != model || active_dim != dim,
            _ => active_vectors > 0,
        })
    }

    fn prepare_staging(&self, model: &str, dim: usize) -> Result<()> {
        ensure_staging_table(self.store.connection())?;
        let incompatible: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM temp.canonical_search_vector_staging
             WHERE model<>?1 OR dim<>?2",
            rusqlite::params![model, dim as i64],
            |row| row.get(0),
        )?;
        if incompatible > 0 {
            self.store
                .connection()
                .execute("DELETE FROM temp.canonical_search_vector_staging", [])?;
        }
        // Another connection may rebuild the shared unit set while this
        // connection's TEMP staging survives. Drop rows that no longer belong
        // to the current set; changed rows are re-embedded by pending_units.
        self.store.connection().execute(
            "DELETE FROM temp.canonical_search_vector_staging
             WHERE knowledge_id NOT IN (SELECT knowledge_id FROM canonical_vector_unit)",
            [],
        )?;
        Ok(())
    }

    fn staging_complete_on(connection: &Connection, model: &str, dim: usize) -> Result<bool> {
        let (total_units, units, valid) = staged_generation_counts_on(connection, model, dim)?;
        if total_units > 0 && units == 0 {
            return Err(EngineError::InvalidState(ALL_UNITS_STALE_MESSAGE.into()));
        }
        Ok(units > 0 && valid == units)
    }

    fn activate_staging_in(connection: &Connection, model: &str, dim: usize) -> Result<()> {
        if !Self::staging_complete_on(connection, model, dim)? {
            return Err(EngineError::InvalidState(
                "cannot activate an incomplete staged vector generation".into(),
            ));
        }
        let target_join = TARGET_UNITS_JOIN;
        let expected: i64 = connection.query_row(
            &format!("SELECT COUNT(*) FROM canonical_vector_unit u {target_join}"),
            [],
            |row| row.get(0),
        )?;
        connection.execute("DELETE FROM canonical_search_vector", [])?;
        connection.execute(
            &format!(
                "INSERT INTO canonical_search_vector(
                    knowledge_id,revision_id,model,dim,embedding,content_hash,commit_seq,created_at
                 )
                 SELECT s.knowledge_id,s.revision_id,s.model,s.dim,s.embedding,s.content_hash,s.commit_seq,s.created_at
                 FROM temp.canonical_search_vector_staging s
                 JOIN canonical_vector_unit u ON u.knowledge_id=s.knowledge_id
                   AND u.revision_id=s.revision_id AND u.content_hash=s.content_hash
                 {target_join}
                 WHERE s.model=?1 AND s.dim=?2"
            ),
            rusqlite::params![model, dim as i64],
        )?;
        let activated: i64 = connection.query_row(
            "SELECT COUNT(*) FROM canonical_search_vector WHERE model=?1 AND dim=?2",
            rusqlite::params![model, dim as i64],
            |row| row.get(0),
        )?;
        if activated != expected {
            return Err(EngineError::InvalidState(format!(
                "activated {activated} vectors but expected {expected} target units"
            )));
        }
        record_validated_index_identity_on(connection, model, dim, expected.max(0) as u64)?;
        crate::retrieval::advance_retrieval_generation(connection)?;
        connection.execute("DELETE FROM temp.canonical_search_vector_staging", [])?;
        Ok(())
    }

    fn restore_non_staging_identity_on(
        connection: &Connection,
        model: &str,
        dim: usize,
        embedded: u64,
    ) -> Result<()> {
        let (total_units, units, vectors, valid) =
            active_generation_counts_on(connection, model, dim)?;
        if total_units > 0 && units == 0 {
            return Err(EngineError::InvalidState(ALL_UNITS_STALE_MESSAGE.into()));
        }
        let mut identity_changed = false;
        if units > 0 && units == vectors && units == valid {
            validate_active_generation_on(connection, model, dim)?;
            identity_changed =
                record_index_identity_on(connection, model, dim, vectors.max(0) as u64)?;
        }
        if embedded > 0 || identity_changed {
            crate::retrieval::advance_retrieval_generation(connection)?;
        }
        Ok(())
    }

    /// Embed up to `limit` pending units and report how many remain.
    ///
    /// Returns after each bounded batch so the caller stays responsive and a
    /// same-model crash loses at most one committed batch. A cross-model crash
    /// discards connection-local staging and preserves the old active generation.
    pub fn backfill(
        &self,
        embedder: &dyn crate::model::Embedder,
        limit: usize,
    ) -> Result<BackfillProgress> {
        let staging = self.requires_staging(embedder.model(), embedder.dim())?;
        if staging {
            self.prepare_staging(embedder.model(), embedder.dim())?;
        }
        let vector_table = if staging {
            STAGING_TABLE
        } else {
            "canonical_search_vector"
        };
        let units = self.pending_units_from(
            vector_table,
            Some((embedder.model(), embedder.dim())),
            limit.clamp(1, BACKFILL_CHUNK),
        )?;
        let mut embedded = 0_u64;
        let mut activated = false;
        if units.is_empty() {
            if staging {
                // A previous activation may have failed after the final staging
                // write. Retrying must be able to publish an already-complete stage.
                let staged_rows: i64 = self.store.connection().query_row(
                    "SELECT COUNT(*) FROM temp.canonical_search_vector_staging",
                    [],
                    |row| row.get(0),
                )?;
                if staged_rows > 0
                    && Self::staging_complete_on(
                        self.store.connection(),
                        embedder.model(),
                        embedder.dim(),
                    )?
                {
                    let transaction = self.store.connection().unchecked_transaction()?;
                    Self::activate_staging_in(&transaction, embedder.model(), embedder.dim())?;
                    transaction.commit()?;
                    activated = true;
                }
            } else {
                // Vectors may already cover every target unit while identity metadata
                // is missing or stale (e.g. after clear_vectors or legacy manual writes).
                let transaction = self.store.connection().unchecked_transaction()?;
                Self::restore_non_staging_identity_on(
                    &transaction,
                    embedder.model(),
                    embedder.dim(),
                    0,
                )?;
                transaction.commit()?;
            }
        } else {
            let texts: Vec<String> = units.iter().map(|unit| unit.text.clone()).collect();
            let embeddings = embedder.embed(&texts)?;
            if embeddings.len() != units.len() {
                return Err(EngineError::InvalidData(format!(
                    "provider returned {} vectors for {} units",
                    embeddings.len(),
                    units.len()
                )));
            }
            for embedding in &embeddings {
                validate_vector_values(embedding, embedder.dim(), "document embedding")?;
            }
            let transaction = self.store.connection().unchecked_transaction()?;
            for (unit, embedding) in units.iter().zip(embeddings.iter()) {
                let hash = ContentHash::from_bytes(unit.text.as_bytes());
                let changed = Self::upsert_embedding_row_in(
                    &transaction,
                    vector_table,
                    &unit.knowledge_id,
                    &unit.revision_id,
                    embedding,
                    &hash,
                    embedder.model(),
                )?;
                embedded += u64::from(changed);
            }
            if staging {
                if Self::staging_complete_on(&transaction, embedder.model(), embedder.dim())? {
                    Self::activate_staging_in(&transaction, embedder.model(), embedder.dim())?;
                    activated = true;
                }
            } else {
                Self::restore_non_staging_identity_on(
                    &transaction,
                    embedder.model(),
                    embedder.dim(),
                    embedded,
                )?;
            }
            transaction.commit()?;
        }
        let remaining = self.remaining_for(
            if staging && !activated {
                STAGING_TABLE
            } else {
                "canonical_search_vector"
            },
            embedder.model(),
            embedder.dim(),
        )?;
        Ok(BackfillProgress {
            embedded,
            remaining,
        })
    }

    /// Full refresh: rebuild units, then embed everything still pending.
    ///
    /// Unbounded, so it is meant for the CLI; the HTTP path uses `backfill`.
    pub fn refresh_with(&self, embedder: &dyn crate::model::Embedder) -> Result<u64> {
        self.rebuild_units()?;
        let mut total = 0_u64;
        loop {
            let progress = self.backfill(embedder, BACKFILL_CHUNK)?;
            total += progress.embedded;
            if progress.remaining == 0 || progress.embedded == 0 {
                break;
            }
        }
        record_index_identity(self.store, embedder.model(), embedder.dim(), total)?;
        Ok(total)
    }

    /// Coverage by object kind.
    pub fn coverage(&self) -> Result<serde_json::Value> {
        // Count only current active head target units (same TARGET_UNITS_JOIN admission as
        // backfill/search), so outdated unit rows left behind after revision changes do not
        // masquerade as an eternal vector backlog.
        let mut statement = self.store.connection().prepare(
            "SELECT u.unit_kind,
                    COUNT(*) AS total,
                    SUM(CASE WHEN v.knowledge_id IS NOT NULL
                              AND v.content_hash = u.content_hash
                              AND v.revision_id = u.revision_id THEN 1 ELSE 0 END) AS embedded
             FROM canonical_vector_unit u
             JOIN knowledge_object ko ON ko.knowledge_id=u.knowledge_id
               AND ko.head_revision=u.revision_id AND ko.state='active'
             LEFT JOIN canonical_search_vector v ON v.knowledge_id = u.knowledge_id
             GROUP BY u.unit_kind ORDER BY 2 DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut by_kind = Vec::new();
        let mut total = 0_i64;
        let mut embedded = 0_i64;
        for row in rows {
            let (kind, count, ready) = row?;
            total += count;
            embedded += ready;
            by_kind.push(serde_json::json!({
                "kind": kind, "total": count, "embedded": ready, "pending": count - ready
            }));
        }
        Ok(serde_json::json!({
            "total": total,
            "embedded": embedded,
            "pending": total - embedded,
            "coverage": if total == 0 { 0.0 } else { embedded as f64 / total as f64 },
            "by_kind": by_kind
        }))
    }

    /// Brute-force cosine recall.
    ///
    /// At this corpus size an ANN index would cost more than it saves; the scan
    /// stays in the low tens of milliseconds.
    pub fn search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorCandidate>> {
        let Some(model) = meta_value_on(self.store.connection(), "vector_model")? else {
            return Ok(Vec::new());
        };
        let Some(dim) = meta_value_on(self.store.connection(), "vector_dim")?
            .and_then(|value| value.parse::<usize>().ok())
        else {
            return Ok(Vec::new());
        };
        self.search_for_provider(query, limit, &model, dim)
    }

    /// Search only the generation explicitly selected by both stored metadata
    /// and the request provider. All predicates share one SQLite statement, so
    /// a concurrent activation can yield an empty route but never a mixed one.
    pub fn search_for_provider(
        &self,
        query: &[f32],
        limit: usize,
        provider_model: &str,
        provider_dim: usize,
    ) -> Result<Vec<VectorCandidate>> {
        validate_vector_values(query, provider_dim, "query")?;
        let connection = self.store.connection();
        let key = matrix_cache_key(connection, provider_model, provider_dim, "default")?;
        let slot = (
            key.db_path.clone(),
            key.provider_model.clone(),
            key.provider_dim,
            key.pool.clone(),
        );
        // Cheap row cap before pulling BLOBs: oversized corpora stay on the uncached SQL path.
        let total_vectors: i64 =
            connection.query_row("SELECT COUNT(*) FROM canonical_search_vector", [], |row| {
                row.get(0)
            })?;
        if total_vectors > MAX_CACHED_VECTOR_ROWS as i64 {
            return self.search_for_provider_uncached(query, limit, provider_model, provider_dim);
        }
        // Single-flight: all concurrent callers for the same generation share one OnceLock cell
        // so only ONE thread builds the matrix; the rest wait and reuse the Arc (no 16x stampede).
        let cell: Arc<MatrixInit> = {
            let mut cache = matrix_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = cache.get(&slot).filter(|entry| entry.key == key) {
                Arc::clone(&existing.matrix)
            } else {
                if cache.len() >= MAX_MATRIX_CACHE_SLOTS && !cache.contains_key(&slot) {
                    if let Some(victim) = cache.keys().next().cloned() {
                        cache.remove(&victim);
                    }
                }
                let fresh = Arc::new(MatrixInit::new());
                cache.insert(
                    slot.clone(),
                    MatrixCacheEntry {
                        key: key.clone(),
                        matrix: Arc::clone(&fresh),
                    },
                );
                fresh
            }
        };
        let built = cell.get_or_init(|| {
            let r = VectorMatrix::load(connection, provider_model, provider_dim).map(Arc::new);
            #[cfg(test)]
            {
                let counts = matrix_cache_builds_by_model();
                let mut map = counts.lock().unwrap_or_else(PoisonError::into_inner);
                *map.entry(provider_model.to_owned()).or_insert(0) += 1;
            }
            r.map_err(|error| format!("{error}"))
        });
        let matrix = match built {
            Ok(matrix) => Arc::clone(matrix),
            Err(message) => {
                // Remove failed cell so later callers can retry instead of caching an error forever.
                let mut cache = matrix_cache()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if cache
                    .get(&slot)
                    .is_some_and(|e| Arc::ptr_eq(&e.matrix, &cell))
                {
                    cache.remove(&slot);
                }
                return Err(EngineError::InvalidData(message.clone()));
            }
        };
        // If another connection committed a new generation mid-build, do not keep serving this
        // snapshot from cache; current caller still gets this consistent snapshot.
        if crate::retrieval::retrieval_generation(connection)? != key.generation {
            let mut cache = matrix_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cache
                .get(&slot)
                .is_some_and(|e| Arc::ptr_eq(&e.matrix, &cell))
            {
                cache.remove(&slot);
            }
        }
        matrix.search(query, limit)
    }

    /// Uncached reference path: full 6-table SQL pull and per-row decode on every query.
    fn search_for_provider_uncached(
        &self,
        query: &[f32],
        limit: usize,
        provider_model: &str,
        provider_dim: usize,
    ) -> Result<Vec<VectorCandidate>> {
        validate_vector_values(query, provider_dim, "query")?;
        let mut statement = self.store.connection().prepare(SEARCH_VECTOR_SQL)?;
        let rows = statement.query_map(
            rusqlite::params![provider_model, provider_dim as i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )?;
        let mut candidates = Vec::new();
        for row in rows {
            let (knowledge_id, revision_id, blob) = row?;
            if blob.len() != provider_dim * 4 {
                return Err(EngineError::InvalidData(format!(
                    "active vector blob length {} does not match dimension {provider_dim}",
                    blob.len()
                )));
            }
            let embedding = unpack_f32(&blob);
            validate_vector_values(&embedding, provider_dim, "active embedding")?;
            let score = cosine_similarity(query, &embedding);
            if !score.is_finite() {
                return Err(EngineError::InvalidData(
                    "active vector produced a non-finite cosine score".into(),
                ));
            }
            candidates.push(VectorCandidate {
                knowledge_id: KnowledgeId::from_value(knowledge_id)
                    .map_err(EngineError::InvalidData)?,
                revision_id: RevisionId::from_value(revision_id)
                    .map_err(EngineError::InvalidData)?,
                score,
            });
        }
        candidates.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.knowledge_id.cmp(&right.knowledge_id))
        });
        candidates.truncate(limit);
        Ok(candidates)
    }

    fn ensure_active_writer_compatible(
        connection: &Connection,
        model: &str,
        dim: usize,
    ) -> Result<()> {
        let active_model = meta_value_on(connection, "vector_model")?;
        let active_dim =
            meta_value_on(connection, "vector_dim")?.and_then(|value| value.parse::<usize>().ok());
        let incompatible_identity = active_model
            .as_deref()
            .is_some_and(|active_model| active_model != model)
            || active_dim.is_some_and(|active_dim| active_dim != dim);
        let incompatible_row = connection
            .query_row(
                "SELECT model,dim FROM canonical_search_vector
                 WHERE model<>?1 OR dim<>?2 LIMIT 1",
                rusqlite::params![model, dim as i64],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        if incompatible_identity || incompatible_row.is_some() {
            return Err(EngineError::InvalidState(format!(
                "active vector model/dimension rejects low-level {model}:{dim} write; use staged refresh"
            )));
        }
        Ok(())
    }

    /// Low-level active-table writer for the current model and dimension; it
    /// does not activate a staged generation. Cross-model maintenance must use
    /// `backfill` or `refresh_with` instead of overwriting an active row.
    pub fn upsert_embedding(
        &self,
        knowledge_id: &KnowledgeId,
        revision_id: &RevisionId,
        embedding: &[f32],
        content_hash: &ContentHash,
        model: &str,
    ) -> Result<()> {
        let transaction = self.store.connection().unchecked_transaction()?;
        Self::ensure_active_writer_compatible(&transaction, model, embedding.len())?;
        let changed = Self::upsert_embedding_row_in(
            &transaction,
            "canonical_search_vector",
            knowledge_id,
            revision_id,
            embedding,
            content_hash,
            model,
        )?;
        if changed {
            crate::retrieval::advance_retrieval_generation(&transaction)?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn upsert_embedding_row_in(
        connection: &Connection,
        table: &str,
        knowledge_id: &KnowledgeId,
        revision_id: &RevisionId,
        embedding: &[f32],
        content_hash: &ContentHash,
        model: &str,
    ) -> Result<bool> {
        validate_vector_values(embedding, embedding.len(), "document embedding")?;
        let blob = pack_f32(embedding);
        let existing = connection
            .query_row(
                &format!(
                    "SELECT revision_id,model,dim,embedding,content_hash
                     FROM {table} WHERE knowledge_id=?1"
                ),
                [knowledge_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        if existing.as_ref().is_some_and(|current| {
            current.0 == revision_id.as_str()
                && current.1 == model
                && current.2 == embedding.len() as i64
                && current.3 == blob
                && current.4 == content_hash.as_str()
        }) {
            return Ok(false);
        }
        let sql = format!(
            "INSERT INTO {table}(
                knowledge_id, revision_id, model, dim, embedding, content_hash, commit_seq, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,0,?7)
             ON CONFLICT(knowledge_id) DO UPDATE SET
                revision_id = excluded.revision_id,
                embedding = excluded.embedding,
                content_hash = excluded.content_hash,
                 model = excluded.model,
                 dim = excluded.dim,
                 created_at = excluded.created_at"
        );
        connection.execute(
            &sql,
            rusqlite::params![
                knowledge_id.as_str(),
                revision_id.as_str(),
                model,
                embedding.len() as i64,
                blob,
                content_hash.as_str(),
                chrono::Utc::now().to_rfc3339()
            ],
        )?;
        Ok(true)
    }
}

/// Immutable in-memory matrix for one exact `(db_path, model, dim, G, vector_meta)` snapshot.
///
/// Lifecycle symmetry: created outside the cache lock on a miss, shared immutably via `Arc`,
/// replaced in-place under the same `(db_path, model, dim)` slot on the next generation, and
/// freed as soon as the last in-flight reader drops its `Arc` (or evicted at the 32-slot cap).
struct VectorMatrix {
    rows: usize,
    dim: usize,
    data: Vec<f32>,
    ids: Vec<KnowledgeId>,
    revs: Vec<RevisionId>,
    norm_b_sqrt: Vec<f64>,
    norm_b_zero: Vec<bool>,
}

impl VectorMatrix {
    fn load(connection: &Connection, provider_model: &str, provider_dim: usize) -> Result<Self> {
        let mut statement = connection.prepare(SEARCH_VECTOR_SQL)?;
        let rows = statement.query_map(
            rusqlite::params![provider_model, provider_dim as i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )?;
        let mut data = Vec::new();
        let mut ids = Vec::new();
        let mut revs = Vec::new();
        let mut norm_b_sqrt = Vec::new();
        let mut norm_b_zero = Vec::new();
        for row in rows {
            let (knowledge_id, revision_id, blob) = row?;
            if blob.len() != provider_dim * 4 {
                return Err(EngineError::InvalidData(format!(
                    "active vector blob length {} does not match dimension {provider_dim}",
                    blob.len()
                )));
            }
            let embedding = unpack_f32(&blob);
            validate_vector_values(&embedding, provider_dim, "active embedding")?;
            // Accumulate norm_b in the exact index order of cosine_similarity so sqrt bits match.
            let mut norm_b = 0.0_f64;
            for value in &embedding {
                let right = f64::from(*value);
                norm_b += right * right;
            }
            norm_b_zero.push(norm_b == 0.0);
            norm_b_sqrt.push(norm_b.sqrt());
            data.extend_from_slice(&embedding);
            ids.push(KnowledgeId::from_value(knowledge_id).map_err(EngineError::InvalidData)?);
            revs.push(RevisionId::from_value(revision_id).map_err(EngineError::InvalidData)?);
        }
        Ok(Self {
            rows: ids.len(),
            dim: provider_dim,
            data,
            ids,
            revs,
            norm_b_sqrt,
            norm_b_zero,
        })
    }

    /// Exact cosine scores + O(N) top-k selection; no string allocation until the final `limit` rows.
    fn search(&self, query: &[f32], limit: usize) -> Result<Vec<VectorCandidate>> {
        if limit == 0 || self.rows == 0 {
            return Ok(Vec::new());
        }
        // Query-side norm_a accumulated once in the same index order as cosine_similarity.
        let mut norm_a = 0.0_f64;
        for value in query {
            let left = f64::from(*value);
            norm_a += left * left;
        }
        let norm_a_sqrt = norm_a.sqrt();
        // Parallelize across disjoint rows (each row keeps sequential f64 dot accumulation,
        // so every score is bit-identical to single-thread cosine_similarity). Small matrices
        // score on the current thread to avoid thread spawn overhead.
        // Only very large matrices spawn scoped threads; typical corpora score single-threaded
        // on contiguous f32 rows (~ms scale) so N concurrent queries never create N*8 threads.
        let workers = if self.rows >= 131_072 && self.dim >= 8 {
            std::thread::available_parallelism()
                .map_or(4, |count| count.get())
                .min(8)
                .min(self.rows.div_ceil(64))
        } else {
            1
        };
        let mut scored: Vec<(usize, f64)> = Vec::with_capacity(self.rows);
        if workers > 1 {
            // Dynamic work-stealing over small row chunks avoids E-core / external-load stragglers.
            let chunk_rows = self.rows.div_ceil(workers * 8).max(32);
            let chunk_count = self.rows.div_ceil(chunk_rows);
            let next_chunk = std::sync::atomic::AtomicUsize::new(0);
            let dim = self.dim;
            let parts = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(|| {
                            let mut local = Vec::new();
                            loop {
                                let chunk_idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                                if chunk_idx >= chunk_count {
                                    break;
                                }
                                let row_start = chunk_idx * chunk_rows;
                                let row_end = (row_start + chunk_rows).min(self.rows);
                                for row in row_start..row_end {
                                    let start = row * dim;
                                    local.push((
                                        row,
                                        cosine_row_with_norms(
                                            query,
                                            &self.data[start..start + dim],
                                            norm_a,
                                            norm_a_sqrt,
                                            self.norm_b_sqrt[row],
                                            self.norm_b_zero[row],
                                        ),
                                    ));
                                }
                            }
                            local
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|handle| handle.join().ok())
                    .collect::<Vec<_>>()
            });
            for part in parts {
                scored.extend(part);
            }
        }
        if scored.len() != self.rows {
            // Fallback also serves small matrices that run on the current thread.
            scored.clear();
            scored.reserve(self.rows);
            for row in 0..self.rows {
                let start = row * self.dim;
                scored.push((
                    row,
                    cosine_row_with_norms(
                        query,
                        &self.data[start..start + self.dim],
                        norm_a,
                        norm_a_sqrt,
                        self.norm_b_sqrt[row],
                        self.norm_b_zero[row],
                    ),
                ));
            }
        }
        if scored.iter().any(|(_, score)| !score.is_finite()) {
            return Err(EngineError::InvalidData(
                "active vector produced a non-finite cosine score".into(),
            ));
        }
        let keep = limit.min(scored.len());
        if scored.len() > keep {
            // Partition by the exact full sort order (score desc, knowledge_id asc) so
            // boundary ties pick the exact same knowledge_ids as a full sort.
            let ids = &self.ids;
            scored.select_nth_unstable_by(keep, |a, b| {
                b.1.total_cmp(&a.1).then_with(|| ids[a.0].cmp(&ids[b.0]))
            });
        }
        let mut out: Vec<VectorCandidate> = scored[..keep]
            .iter()
            .map(|(idx, score)| VectorCandidate {
                knowledge_id: self.ids[*idx].clone(),
                revision_id: self.revs[*idx].clone(),
                score: *score,
            })
            .collect();
        out.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.knowledge_id.cmp(&right.knowledge_id))
        });
        Ok(out)
    }
}

/// Row-local cosine using precomputed norms; keeps identical sequential f64 addition order
/// so the returned bits equal `cosine_similarity(query, vector)` exactly.
#[inline]
fn cosine_row_with_norms(
    query: &[f32],
    vector: &[f32],
    norm_a: f64,
    norm_a_sqrt: f64,
    norm_b_sqrt: f64,
    norm_b_zero: bool,
) -> f64 {
    let mut dot = 0.0_f64;
    for (left, right) in query.iter().zip(vector.iter()) {
        dot += f64::from(*left) * f64::from(*right);
    }
    if norm_a == 0.0 || norm_b_zero {
        0.0
    } else {
        dot / (norm_a_sqrt * norm_b_sqrt)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct MatrixCacheKey {
    db_path: String,
    pool: String,
    provider_model: String,
    provider_dim: usize,
    generation: u64,
    vector_model: Option<String>,
    vector_dim: Option<String>,
    vector_state: Option<String>,
}

type MatrixInit = std::sync::OnceLock<std::result::Result<Arc<VectorMatrix>, String>>;

struct MatrixCacheEntry {
    key: MatrixCacheKey,
    matrix: Arc<MatrixInit>,
}

type MatrixCacheSlot = (String, String, usize, String);
type MatrixMetaRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn matrix_cache() -> &'static Mutex<HashMap<MatrixCacheSlot, MatrixCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<MatrixCacheSlot, MatrixCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn matrix_cache_key(
    connection: &Connection,
    provider_model: &str,
    provider_dim: usize,
    pool: &str,
) -> Result<MatrixCacheKey> {
    let (db_file, generation_str, vector_model, vector_dim, vector_state): MatrixMetaRow =
        connection.query_row(
            "SELECT
            (SELECT file FROM pragma_database_list WHERE name='main'),
            (SELECT value FROM canonical_search_meta WHERE key='retrieval_generation'),
            (SELECT value FROM canonical_search_meta WHERE key='vector_model'),
            (SELECT value FROM canonical_search_meta WHERE key='vector_dim'),
            (SELECT value FROM canonical_search_meta WHERE key='vector_state')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
    let generation = match generation_str {
        Some(value) => value.parse::<u64>().map_err(|error| {
            EngineError::InvalidData(format!("invalid retrieval_generation: {error}"))
        })?,
        None => 0,
    };
    let raw_path = db_file.unwrap_or_default();
    let db_path = if raw_path.is_empty() {
        format!("memory:{connection:p}")
    } else {
        std::fs::canonicalize(&raw_path)
            .unwrap_or_else(|_| std::path::PathBuf::from(&raw_path))
            .to_string_lossy()
            .into_owned()
    };
    Ok(MatrixCacheKey {
        db_path,
        pool: pool.to_owned(),
        provider_model: provider_model.to_owned(),
        provider_dim,
        generation,
        vector_model,
        vector_dim,
        vector_state,
    })
}

#[cfg(test)]
fn matrix_cache_builds_by_model() -> &'static Mutex<HashMap<String, usize>> {
    static COUNTS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn matrix_cache_build_count_for(model: &str) -> usize {
    matrix_cache_builds_by_model()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(model)
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
fn matrix_cache_slot_count_for_model(model: &str, dim: usize) -> usize {
    matrix_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .filter(|entry| entry.key.provider_model == model && entry.key.provider_dim == dim)
        .count()
}

pub fn pack_f32(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for value in vec {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

pub fn unpack_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (left, right) in a.iter().zip(b.iter()) {
        let left = f64::from(*left);
        let right = f64::from(*right);
        dot += left * right;
        norm_a += left * left;
        norm_b += right * right;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// Lifecycle of the semantic index, derived from stored metadata.
///
/// Mismatched (model, dim) is not a detail to skip over: mixing vectors from two
/// models produces meaningless similarity, so the channel is disabled instead.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorLifecycle {
    /// No provider configured.
    Disabled,
    /// Provider configured and the stored vectors match it.
    Ready,
    /// Provider changed; stored vectors were built by a different model or dim.
    Stale,
    /// Provider configured but no vectors exist yet.
    Empty,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VectorState {
    pub lifecycle: VectorLifecycle,
    pub provider_model: String,
    pub provider_dim: usize,
    pub index_model: Option<String>,
    pub index_dim: Option<usize>,
    pub vectors: i64,
    /// True when the semantic channel may be used for this query.
    pub usable: bool,
}

fn meta_value_on(connection: &Connection, key: &str) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
}

fn set_meta_on(connection: &Connection, key: &str, value: &str) -> Result<()> {
    connection.execute(
        "INSERT INTO canonical_search_meta(key,value) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// Record which provider produced the current vectors.
pub fn record_index_identity(store: &Store, model: &str, dim: usize, inserted: u64) -> Result<()> {
    let transaction = store.connection().unchecked_transaction()?;
    let identity_changed = record_validated_index_identity_on(&transaction, model, dim, inserted)?;
    if identity_changed {
        crate::retrieval::advance_retrieval_generation(&transaction)?;
    }
    transaction.commit()?;
    Ok(())
}

/// Returns `(total_units, target_units, valid_staged_rows)`.
fn staged_generation_counts_on(
    connection: &Connection,
    model: &str,
    dim: usize,
) -> Result<(i64, i64, i64)> {
    let total_units: i64 =
        connection.query_row("SELECT COUNT(*) FROM canonical_vector_unit", [], |row| {
            row.get(0)
        })?;
    let units: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM canonical_vector_unit u {TARGET_UNITS_JOIN}"),
        [],
        |row| row.get(0),
    )?;
    let valid: i64 = connection.query_row(
        &format!(
            "SELECT COUNT(*) FROM canonical_vector_unit u
             {TARGET_UNITS_JOIN}
             JOIN temp.canonical_search_vector_staging s ON s.knowledge_id=u.knowledge_id
             WHERE s.revision_id=u.revision_id AND s.content_hash=u.content_hash
               AND s.model=?1 AND s.dim=?2 AND LENGTH(s.embedding)=?2*4"
        ),
        rusqlite::params![model, dim as i64],
        |row| row.get(0),
    )?;
    Ok((total_units, units, valid))
}

/// Returns `(total_units, target_units, active_vectors, valid_active_vectors)`.
fn active_generation_counts_on(
    connection: &Connection,
    model: &str,
    dim: usize,
) -> Result<(i64, i64, i64, i64)> {
    let total_units: i64 =
        connection.query_row("SELECT COUNT(*) FROM canonical_vector_unit", [], |row| {
            row.get(0)
        })?;
    let units: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM canonical_vector_unit u {TARGET_UNITS_JOIN}"),
        [],
        |row| row.get(0),
    )?;
    let vectors: i64 =
        connection.query_row("SELECT COUNT(*) FROM canonical_search_vector", [], |row| {
            row.get(0)
        })?;
    let valid: i64 = connection.query_row(
        &format!(
            "SELECT COUNT(*) FROM canonical_vector_unit u
             {TARGET_UNITS_JOIN}
             JOIN canonical_search_vector v ON v.knowledge_id=u.knowledge_id
               AND v.revision_id=u.revision_id AND v.content_hash=u.content_hash
             WHERE v.model=?1 AND v.dim=?2 AND LENGTH(v.embedding)=?2*4"
        ),
        rusqlite::params![model, dim as i64],
        |row| row.get(0),
    )?;
    Ok((total_units, units, vectors, valid))
}

fn validate_active_generation_on(connection: &Connection, model: &str, dim: usize) -> Result<()> {
    let (total_units, units, vectors, valid) = active_generation_counts_on(connection, model, dim)?;
    if total_units > 0 && units == 0 {
        return Err(EngineError::InvalidState(ALL_UNITS_STALE_MESSAGE.into()));
    }
    if units != vectors || units != valid {
        return Err(EngineError::InvalidState(format!(
            "incomplete active vector generation: units={units}, vectors={vectors}, valid={valid}"
        )));
    }
    let mut statement = connection.prepare(
        "SELECT knowledge_id,embedding FROM canonical_search_vector ORDER BY knowledge_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (knowledge_id, blob) = row?;
        if blob.len() != dim * 4 {
            return Err(EngineError::InvalidData(format!(
                "active vector {knowledge_id} has invalid blob length {}",
                blob.len()
            )));
        }
        validate_vector_values(&unpack_f32(&blob), dim, "active embedding")?;
    }
    Ok(())
}

fn record_validated_index_identity_on(
    connection: &Connection,
    model: &str,
    dim: usize,
    inserted: u64,
) -> Result<bool> {
    validate_active_generation_on(connection, model, dim)?;
    record_index_identity_on(connection, model, dim, inserted)
}

/// Persist active identity in the caller's transaction. The refresh count is
/// diagnostic only: changing it never supplies a retrieval version.
fn record_index_identity_on(
    connection: &Connection,
    model: &str,
    dim: usize,
    inserted: u64,
) -> Result<bool> {
    let old_model = meta_value_on(connection, "vector_model")?;
    let old_dim = meta_value_on(connection, "vector_dim")?;
    let old_state = meta_value_on(connection, "vector_state")?;
    let old_refreshed = meta_value_on(connection, "vector_refreshed")?;
    let dim = dim.to_string();
    let refreshed = inserted.to_string();
    let identity_changed = old_model.as_deref() != Some(model)
        || old_dim.as_deref() != Some(dim.as_str())
        || old_state.as_deref() != Some("ready");
    if old_model.as_deref() != Some(model) {
        set_meta_on(connection, "vector_model", model)?;
    }
    if old_dim.as_deref() != Some(dim.as_str()) {
        set_meta_on(connection, "vector_dim", &dim)?;
    }
    if old_state.as_deref() != Some("ready") {
        set_meta_on(connection, "vector_state", "ready")?;
    }
    if old_refreshed.as_deref() != Some(refreshed.as_str()) {
        set_meta_on(connection, "vector_refreshed", &refreshed)?;
    }
    Ok(identity_changed)
}

/// Mark the index stale, e.g. after the embedding configuration changed.
pub fn mark_stale(store: &Store) -> Result<()> {
    let transaction = store.connection().unchecked_transaction()?;
    let changed = meta_value_on(&transaction, "vector_state")?.as_deref() != Some("stale");
    if changed {
        set_meta_on(&transaction, "vector_state", "stale")?;
        crate::retrieval::advance_retrieval_generation(&transaction)?;
    }
    transaction.commit()?;
    Ok(())
}

/// Resolve the current lifecycle against the active provider.
/// Fast boolean usability check for hot search paths: skips total COUNT(*) and uses
/// `SELECT 1 ... LIMIT 1` with `v` (vector table) as the CROSS JOIN outer table so SQLite
/// probes the first valid vector and stops (~microseconds instead of ~46ms / >1s cold
/// full-table COUNT driven from 132k active knowledge_object rows).
pub fn is_usable(store: &Store, provider: Option<(String, usize)>) -> Result<bool> {
    let Some((provider_model, provider_dim)) = provider else {
        return Ok(false);
    };
    let index_model = meta_value_on(store.connection(), "vector_model")?;
    let index_dim = meta_value_on(store.connection(), "vector_dim")?;
    let index_state = meta_value_on(store.connection(), "vector_state")?;
    let matches = index_model.as_deref() == Some(provider_model.as_str())
        && index_dim.as_deref() == Some(provider_dim.to_string().as_str())
        && index_state.as_deref() == Some("ready");
    if !matches {
        return Ok(false);
    }
    let found: Option<i64> = store
        .connection()
        .query_row(
            "SELECT 1 FROM canonical_search_vector v
         CROSS JOIN knowledge_object ko ON ko.knowledge_id=v.knowledge_id
           AND ko.head_revision=v.revision_id AND ko.state='active'
         CROSS JOIN canonical_vector_unit u ON u.knowledge_id=v.knowledge_id
           AND u.revision_id=v.revision_id AND u.content_hash=v.content_hash
         WHERE v.model=?1 AND v.dim=?2 LIMIT 1",
            rusqlite::params![provider_model, provider_dim as i64],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub fn state(store: &Store, provider: Option<(String, usize)>) -> Result<VectorState> {
    let vectors: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_search_vector",
        [],
        |row| row.get(0),
    )?;
    let index_model = meta_value_on(store.connection(), "vector_model")?;
    let index_dim =
        meta_value_on(store.connection(), "vector_dim")?.and_then(|value| value.parse().ok());
    let index_state = meta_value_on(store.connection(), "vector_state")?;
    let Some((provider_model, provider_dim)) = provider else {
        return Ok(VectorState {
            lifecycle: VectorLifecycle::Disabled,
            provider_model: String::new(),
            provider_dim: 0,
            index_model,
            index_dim,
            vectors,
            usable: false,
        });
    };
    let matches = index_model.as_deref() == Some(provider_model.as_str())
        && index_dim == Some(provider_dim)
        && index_state.as_deref() == Some("ready");
    let current_vectors = if matches {
        store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_search_vector v
             CROSS JOIN knowledge_object ko ON ko.knowledge_id=v.knowledge_id
               AND ko.head_revision=v.revision_id AND ko.state='active'
             CROSS JOIN canonical_vector_unit u ON u.knowledge_id=v.knowledge_id
               AND u.revision_id=v.revision_id AND u.content_hash=v.content_hash
             WHERE v.model=?1 AND v.dim=?2",
            rusqlite::params![provider_model, provider_dim as i64],
            |row| row.get::<_, i64>(0),
        )?
    } else {
        0
    };
    let lifecycle = if vectors == 0 {
        VectorLifecycle::Empty
    } else if matches {
        if current_vectors == 0 {
            VectorLifecycle::Empty
        } else {
            VectorLifecycle::Ready
        }
    } else {
        VectorLifecycle::Stale
    };
    let usable = lifecycle == VectorLifecycle::Ready;
    Ok(VectorState {
        lifecycle,
        provider_model,
        provider_dim,
        index_model,
        index_dim,
        vectors,
        usable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::CanonicalPayload;

    #[test]
    fn cosine_identical_vectors() {
        let value = vec![0.5, 0.5, 0.5, 0.5];
        assert!((cosine_similarity(&value, &value) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn cosine_orthogonal_vectors() {
        let left = vec![1.0, 0.0];
        let right = vec![0.0, 1.0];
        assert!(cosine_similarity(&left, &right).abs() < 1e-9);
    }

    #[test]
    fn pack_unpack_roundtrip() {
        let values = vec![0.25_f32, -1.5, 3.75];
        let packed = pack_f32(&values);
        assert_eq!(unpack_f32(&packed), values);
    }

    #[test]
    fn bodiless_concepts_are_excluded_and_orphan_vectors_pruned() {
        // 空壳 concept 不进向量单元；rebuild 后向量池与单元表一致。
        // 顺序回归：孤儿清理若在单元重插前执行，NOT IN 空集会误删全部向量——
        // 本测试断言有正文对象的向量在 rebuild 后仍然存在。
        use crate::{CanonicalEngine, CommandControl};
        use gswiki_domain::{
            AssertionForm, AssertionPayload, CanonicalPayload, ContentHash, KnowledgeId,
            ValidInterval,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        let mut canonical = CanonicalEngine::new(&mut store);

        let shell_id = KnowledgeId::new();
        canonical
            .publish(
                shell_id.clone(),
                CanonicalPayload::Concept {
                    name: "空壳概念".into(),
                    aliases: vec![],
                    summary: String::new(),
                },
                None,
                CommandControl::new("test", "publish", "shell"),
            )
            .unwrap();
        let readable_id = KnowledgeId::new();
        canonical
            .publish(
                readable_id.clone(),
                CanonicalPayload::Concept {
                    name: "有正文概念".into(),
                    aliases: vec![],
                    summary: "这个概念有足够长的摘要内容，超过二十个字的门槛。".into(),
                },
                None,
                CommandControl::new("test", "publish", "readable"),
            )
            .unwrap();
        let assertion_id = KnowledgeId::new();
        canonical
            .publish(
                assertion_id.clone(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Claim,
                    claim_text: Some("一条有足够正文的断言，用来确认断言单元不受影响。".into()),
                    relation: None,
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new("test", "publish", "assertion"),
            )
            .unwrap();
        let _ = canonical;

        let vectors = crate::vector::VectorIndex::new(&store);
        // 三个对象都先塞入向量（模拟历史池：空壳也曾被嵌入）。
        for id in [&shell_id, &readable_id, &assertion_id] {
            let revision = store
                .connection()
                .query_row(
                    "SELECT head_revision FROM knowledge_object WHERE knowledge_id = ?1",
                    [id.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .unwrap();
            vectors
                .upsert_embedding(
                    id,
                    &gswiki_domain::RevisionId::from_value(revision).unwrap(),
                    &[0.5; 4],
                    &ContentHash::from_bytes(b"fixture"),
                    "test-model",
                )
                .unwrap();
        }
        let before: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM canonical_search_vector", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(before, 3);

        vectors.rebuild_units().unwrap();

        let pool: Vec<String> = store
            .connection()
            .prepare("SELECT knowledge_id FROM canonical_search_vector ORDER BY knowledge_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert!(
            !pool.contains(&shell_id.as_str().to_owned()),
            "空壳 concept 的向量必须被清除: {pool:?}"
        );
        assert!(
            pool.contains(&readable_id.as_str().to_owned())
                && pool.contains(&assertion_id.as_str().to_owned()),
            "有正文对象的向量必须保留（顺序回归防护）: {pool:?}"
        );
    }

    fn next_rand_unit(state: &mut u64) -> f32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (((*state >> 40) as f32) / ((1_u32 << 24) as f32)) * 2.0 - 1.0
    }

    fn assert_bit_identical(left: &[VectorCandidate], right: &[VectorCandidate]) {
        assert_eq!(left.len(), right.len(), "candidate count differs");
        for (a, b) in left.iter().zip(right.iter()) {
            assert_eq!(a.knowledge_id, b.knowledge_id, "knowledge_id order differs");
            assert_eq!(a.revision_id, b.revision_id, "revision_id differs");
            assert_eq!(
                a.score.to_bits(),
                b.score.to_bits(),
                "score bits differ for {}: {} vs {}",
                a.knowledge_id,
                a.score,
                b.score
            );
        }
    }

    /// Publish `vectors.len()` readable concepts, rebuild units, attach `vectors` as active
    /// embeddings for `model`/`dim`, and leave `vector_state='ready'`.
    pub(super) fn seed_active_vectors(
        store: &mut Store,
        model: &str,
        dim: usize,
        vectors: &[Vec<f32>],
        tag: &str,
    ) -> Vec<(KnowledgeId, RevisionId)> {
        for i in 0..vectors.len() {
            CanonicalEngine::new(store)
                .publish(
                    KnowledgeId::new(),
                    CanonicalPayload::Concept {
                        name: format!("{tag} concept {i}"),
                        aliases: vec![],
                        summary: format!(
                            "{tag} summary body for object {i} with enough prose for unit tests."
                        ),
                    },
                    None,
                    CommandControl::new("vector-cache-test", "publish", &format!("{tag}-{i}")),
                )
                .unwrap();
        }
        set_meta_on(store.connection(), "vector_model", model).unwrap();
        set_meta_on(store.connection(), "vector_dim", &dim.to_string()).unwrap();
        set_meta_on(store.connection(), "vector_state", "ready").unwrap();
        let index = VectorIndex::new(store);
        index.rebuild_units().unwrap();
        let units: Vec<(String, String, String)> = store
            .connection()
            .prepare(
                "SELECT knowledge_id, revision_id, content_hash
                 FROM canonical_vector_unit ORDER BY knowledge_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(units.len(), vectors.len());
        let mut out = Vec::with_capacity(units.len());
        for ((kid, rid, hash), vector) in units.iter().zip(vectors.iter()) {
            assert_eq!(vector.len(), dim);
            let kid = KnowledgeId::from_value(kid).unwrap();
            let rid = RevisionId::from_value(rid).unwrap();
            index
                .upsert_embedding(
                    &kid,
                    &rid,
                    vector,
                    &ContentHash::from_value(hash).unwrap(),
                    model,
                )
                .unwrap();
            out.push((kid, rid));
        }
        out
    }

    #[test]
    fn matrix_cache_results_are_bit_identical_to_uncached_reference() {
        for dim in [4_usize, 32] {
            let directory = tempfile::tempdir().unwrap();
            let mut store = crate::Store::open(directory.path()).unwrap();
            let model = format!("matrix-bit-{dim}");
            let mut rng = 0x9e37_79b9_7f4a_7c15_u64 ^ dim as u64;
            let base: Vec<f32> = (0..dim).map(|_| next_rand_unit(&mut rng)).collect();
            let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(64);
            vectors.push(vec![0.0; dim]); // zero norm row
            vectors.push(base.clone());
            vectors.push(base.iter().map(|x| x * 2.0).collect()); // scaled duplicate score
            vectors.push(base.iter().map(|x| x * 0.5).collect()); // scaled duplicate score
            vectors.push(base.clone()); // exact duplicate vector
            vectors.push(base.iter().map(|x| -x).collect()); // opposite vector
            for _ in 6..64 {
                vectors.push((0..dim).map(|_| next_rand_unit(&mut rng)).collect());
            }
            seed_active_vectors(&mut store, &model, dim, &vectors, &model);
            let index = VectorIndex::new(&store);

            let queries = [
                base.clone(),
                vec![0.0; dim], // zero-norm query: every score 0.0, pure id tie-break
                (0..dim)
                    .map(|_| next_rand_unit(&mut rng))
                    .collect::<Vec<f32>>(),
            ];
            let mut first_search = true;
            for query in &queries {
                let uncached = index
                    .search_for_provider_uncached(query, 64, &model, dim)
                    .unwrap();
                for limit in [0_usize, 1, 7, 50, 200] {
                    let before = matrix_cache_build_count_for(&model);
                    let cold = index
                        .search_for_provider(query, limit, &model, dim)
                        .unwrap();
                    let after_first = matrix_cache_build_count_for(&model);
                    let expected_after_first = if first_search {
                        first_search = false;
                        before + 1
                    } else {
                        before
                    };
                    assert_eq!(
                        after_first, expected_after_first,
                        "matrix must build exactly once and stay cached across queries/limits"
                    );
                    let expected = &uncached[..limit.min(uncached.len())];
                    assert_bit_identical(&cold, expected);
                    let warm = index
                        .search_for_provider(query, limit, &model, dim)
                        .unwrap();
                    assert_bit_identical(&warm, expected);
                    assert_eq!(matrix_cache_build_count_for(&model), expected_after_first);
                }
            }
            assert_eq!(
                matrix_cache_slot_count_for_model(&model, dim),
                1,
                "one matrix slot per (db, model, dim)"
            );
            assert!(index
                .search_for_provider(&vec![0.0; dim + 1], 10, &model, dim)
                .is_err());
            let mut bad = base.clone();
            bad[0] = f32::NAN;
            assert!(index.search_for_provider(&bad, 10, &model, dim).is_err());
        }

        // Verify bit-exact tie-break behavior on multi-model rows (both cached and uncached)
        // with heavy score ties and zero-query tie-breaks.
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        let model = "matrix-parallel-branch";
        let dim = 16_usize;
        let mut rng = 777_u64;
        let prototype: Vec<f32> = (0..dim).map(|_| next_rand_unit(&mut rng)).collect();
        let mut vectors = Vec::with_capacity(700);
        for i in 0..700 {
            if i % 5 == 0 {
                vectors.push(vec![0.0; dim]);
            } else if i % 3 == 0 {
                vectors.push(prototype.iter().map(|x| x * (1 + i % 4) as f32).collect());
            } else {
                vectors.push(prototype.clone());
            }
        }
        seed_active_vectors(&mut store, model, dim, &vectors, model);
        let index = VectorIndex::new(&store);
        let queries = [prototype.clone(), vec![0.0; dim]];
        for q in &queries {
            for limit in [0_usize, 1, 7, 50, 333, 700, 900] {
                let cached = index.search_for_provider(q, limit, model, dim).unwrap();
                let cached_warm = index.search_for_provider(q, limit, model, dim).unwrap();
                let uncached = index
                    .search_for_provider_uncached(q, limit, model, dim)
                    .unwrap();
                assert_bit_identical(&cached, &uncached);
                assert_bit_identical(&cached_warm, &uncached);
            }
        }
    }

    #[test]
    fn matrix_cache_invalidates_on_vector_write_lifecycle_and_merge() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        let model = format!("matrix-inv-{}", uuid::Uuid::new_v4().simple());
        let dim = 4;
        let vectors = vec![
            vec![1.0, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0, 0.0],
            vec![0.0, 0.0, 1.0, 0.0],
            vec![0.0, 0.0, 0.0, 1.0],
            vec![1.0, 1.0, 0.0, 0.0],
            vec![0.0, 0.5, 0.5, 0.0],
        ];
        let ids = seed_active_vectors(&mut store, &model, dim, &vectors, &model);
        let query = [1.0, 0.2, 0.0, 0.0];
        let first = VectorIndex::new(&store)
            .search_for_provider(&query, 10, &model, dim)
            .unwrap();
        assert_bit_identical(
            &first,
            &VectorIndex::new(&store)
                .search_for_provider_uncached(&query, 10, &model, dim)
                .unwrap(),
        );

        // 1. Vector write advances G and must be visible immediately; only one slot kept.
        VectorIndex::new(&store)
            .upsert_embedding(
                &ids[1].0,
                &ids[1].1,
                &[1.0, 0.0, 0.0, 0.0],
                &unit_content_hash(&store, &ids[1].0),
                &model,
            )
            .unwrap();
        let after_upsert = VectorIndex::new(&store)
            .search_for_provider(&query, 10, &model, dim)
            .unwrap();
        assert_bit_identical(
            &after_upsert,
            &VectorIndex::new(&store)
                .search_for_provider_uncached(&query, 10, &model, dim)
                .unwrap(),
        );
        let row1 = after_upsert
            .iter()
            .find(|c| c.knowledge_id == ids[1].0)
            .unwrap();
        assert_eq!(
            row1.score.to_bits(),
            cosine_similarity(&query, &[1.0, 0.0, 0.0, 0.0]).to_bits(),
            "updated vector must be scored from fresh matrix"
        );
        assert_eq!(matrix_cache_slot_count_for_model(&model, dim), 1);

        // 2. Canonical revise moves head revision: old revision vector must vanish.
        let target = ids[2].0.clone();
        let old_rev = ids[2].1.clone();
        CanonicalEngine::new(&mut store)
            .publish(
                target.clone(),
                CanonicalPayload::Concept {
                    name: "revised concept".into(),
                    aliases: vec![],
                    summary: "revised summary with enough prose content for canonical validation."
                        .into(),
                },
                Some(old_rev.clone()),
                CommandControl::new("vector-cache-test", "revise", "revise-1"),
            )
            .unwrap();
        let after_revise = VectorIndex::new(&store)
            .search_for_provider(&[0.0, 0.0, 1.0, 0.0], 10, &model, dim)
            .unwrap();
        assert!(!after_revise.iter().any(|c| c.revision_id == old_rev));
        assert!(!after_revise.iter().any(|c| c.knowledge_id == target));
        assert_bit_identical(
            &after_revise,
            &VectorIndex::new(&store)
                .search_for_provider_uncached(&[0.0, 0.0, 1.0, 0.0], 10, &model, dim)
                .unwrap(),
        );
        assert_eq!(matrix_cache_slot_count_for_model(&model, dim), 1);

        // 3. Merge removes duplicate from active JOIN: cached matrix must not return it.
        crate::consolidate::merge_objects(
            &mut store,
            &ids[0].0,
            &ids[3].0,
            "matrix cache merge invalidation",
        )
        .unwrap();
        let after_merge = VectorIndex::new(&store)
            .search_for_provider(&query, 10, &model, dim)
            .unwrap();
        assert!(!after_merge.iter().any(|c| c.knowledge_id == ids[3].0));
        assert_bit_identical(
            &after_merge,
            &VectorIndex::new(&store)
                .search_for_provider_uncached(&query, 10, &model, dim)
                .unwrap(),
        );
        assert_eq!(matrix_cache_slot_count_for_model(&model, dim), 1);

        // 4. Lifecycle mark_stale flips vector_state; search returns empty and stays consistent.
        mark_stale(&store).unwrap();
        let stale = VectorIndex::new(&store)
            .search_for_provider(&query, 10, &model, dim)
            .unwrap();
        assert!(stale.is_empty());
        assert_bit_identical(
            &stale,
            &VectorIndex::new(&store)
                .search_for_provider_uncached(&query, 10, &model, dim)
                .unwrap(),
        );
        set_meta_on(store.connection(), "vector_state", "ready").unwrap();
        crate::retrieval::advance_retrieval_generation(store.connection()).unwrap();
        let restored = VectorIndex::new(&store)
            .search_for_provider(&query, 10, &model, dim)
            .unwrap();
        assert!(!restored.is_empty());

        // 5. Two different DB directories sharing the same G and model/dim never cross-pollute.
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let mut store_a = crate::Store::open(dir_a.path()).unwrap();
        let mut store_b = crate::Store::open(dir_b.path()).unwrap();
        let share_model = format!("matrix-share-{}", uuid::Uuid::new_v4().simple());
        let only_a = seed_active_vectors(
            &mut store_a,
            &share_model,
            4,
            &[vec![1.0, 0.0, 0.0, 0.0], vec![0.0, 1.0, 0.0, 0.0]],
            "db-a",
        );
        let only_b = seed_active_vectors(
            &mut store_b,
            &share_model,
            4,
            &[vec![0.0, 1.0, 0.0, 0.0], vec![1.0, 0.0, 0.0, 0.0]],
            "db-b",
        );
        for s in [&store_a, &store_b] {
            set_meta_on(s.connection(), "retrieval_generation", "42").unwrap();
        }
        let index_a = VectorIndex::new(&store_a);
        let index_b = VectorIndex::new(&store_b);
        for _ in 0..2 {
            let ra = index_a
                .search_for_provider(&[1.0, 0.0, 0.0, 0.0], 10, &share_model, 4)
                .unwrap();
            let rb = index_b
                .search_for_provider(&[1.0, 0.0, 0.0, 0.0], 10, &share_model, 4)
                .unwrap();
            assert_bit_identical(
                &ra,
                &index_a
                    .search_for_provider_uncached(&[1.0, 0.0, 0.0, 0.0], 10, &share_model, 4)
                    .unwrap(),
            );
            assert_bit_identical(
                &rb,
                &index_b
                    .search_for_provider_uncached(&[1.0, 0.0, 0.0, 0.0], 10, &share_model, 4)
                    .unwrap(),
            );
        }
        let ra_top = index_a
            .search_for_provider(&[1.0, 0.0, 0.0, 0.0], 1, &share_model, 4)
            .unwrap()
            .remove(0)
            .knowledge_id;
        let rb_top = index_b
            .search_for_provider(&[1.0, 0.0, 0.0, 0.0], 1, &share_model, 4)
            .unwrap()
            .remove(0)
            .knowledge_id;
        assert_ne!(ra_top, rb_top, "distinct DBs must not share top candidate");
        assert!(only_a.iter().any(|(id, _)| *id == ra_top));
        assert!(only_b.iter().any(|(id, _)| *id == rb_top));
        assert!(!only_a.iter().any(|(id, _)| *id == rb_top));
        assert!(!only_b.iter().any(|(id, _)| *id == ra_top));
        assert_eq!(
            matrix_cache_slot_count_for_model(&share_model, 4),
            2,
            "two distinct DB files coexist in cache slots"
        );

        // 6. Two Store connections (writer + read-only) to the same DB share cache safely.
        let ro_store = crate::Store::open_read_only(dir_a.path()).unwrap();
        let ro_index = VectorIndex::new(&ro_store);
        let ro_hit = ro_index
            .search_for_provider(&[1.0, 0.0, 0.0, 0.0], 10, &share_model, 4)
            .unwrap();
        assert_bit_identical(
            &ro_hit,
            &index_a
                .search_for_provider_uncached(&[1.0, 0.0, 0.0, 0.0], 10, &share_model, 4)
                .unwrap(),
        );
    }

    fn unit_content_hash(store: &Store, kid: &KnowledgeId) -> ContentHash {
        let hash: String = store
            .connection()
            .query_row(
                "SELECT content_hash FROM canonical_vector_unit WHERE knowledge_id=?1",
                [kid.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        ContentHash::from_value(hash).unwrap()
    }

    #[test]
    fn matrix_cache_concurrent_reads_safe() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        let model = format!("matrix-conc-{}", uuid::Uuid::new_v4().simple());
        let dim = 32;
        let mut rng = 42_u64;
        let vectors: Vec<Vec<f32>> = (0..128)
            .map(|_| (0..dim).map(|_| next_rand_unit(&mut rng)).collect())
            .collect();
        seed_active_vectors(&mut store, &model, dim, &vectors, &model);
        let index = VectorIndex::new(&store);
        index
            .search_for_provider(&vectors[0], 20, &model, dim)
            .unwrap();
        let queries: Vec<Vec<f32>> = vectors.iter().take(8).cloned().collect();
        let expected: Vec<Vec<VectorCandidate>> = queries
            .iter()
            .map(|q| {
                index
                    .search_for_provider_uncached(q, 20, &model, dim)
                    .unwrap()
            })
            .collect();
        std::thread::scope(|scope| {
            for t in 0..8 {
                let path = directory.path().to_path_buf();
                let model = &model;
                let queries = &queries;
                let expected = &expected;
                scope.spawn(move || {
                    let ro = crate::Store::open_read_only(&path).unwrap();
                    let ro_index = VectorIndex::new(&ro);
                    for iter in 0..25 {
                        let qi = (t + iter) % queries.len();
                        let limit = if iter % 3 == 0 { 5 } else { 20 };
                        let got = ro_index
                            .search_for_provider(&queries[qi], limit, model, dim)
                            .unwrap();
                        assert_bit_identical(&got, &expected[qi][..limit]);
                    }
                });
            }
        });
        assert_eq!(matrix_cache_slot_count_for_model(&model, dim), 1);
    }

    /// Reproducible benchmark:
    /// `cargo test -p gswiki-engine --lib vector::tests::bench_vector_matrix_cache -- --ignored --nocapture`
    /// Optional real clone DB: `GSWIKI_BENCH_DB=/path/to/gswiki.db` (or its parent directory).
    /// Without `GSWIKI_BENCH_DB`, seeds 50,000 synthetic 1024-dim vectors in a temp DB.
    #[test]
    #[ignore]
    fn bench_vector_matrix_cache() {
        use std::time::Instant;

        fn summarize(mut samples: Vec<f64>) -> (f64, f64, f64) {
            samples.sort_by(f64::total_cmp);
            let mean = samples.iter().sum::<f64>() / samples.len() as f64;
            let p50 = samples[samples.len() / 2];
            let idx = ((samples.len() * 95) / 100).min(samples.len() - 1);
            let p95 = samples[idx];
            (p50, p95, mean)
        }

        let limit = 100_usize;
        let env_db = std::env::var("GSWIKI_BENCH_DB")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let (_synthetic_guard, store) = if let Some(db_path) = env_db {
            let path = std::path::PathBuf::from(db_path);
            let root = if path.is_file() || path.file_name().is_some_and(|name| name == "gswiki.db")
            {
                path.parent().unwrap().to_path_buf()
            } else {
                path
            };
            (None, Store::open_read_only(&root).unwrap())
        } else {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            let model = "bench-synth";
            let dim = 1024_usize;
            let rows = 50_000_usize;
            let now = chrono::Utc::now().to_rfc3339();
            let hash = ContentHash::from_bytes(b"synthetic-bench-unit")
                .as_str()
                .to_owned();
            let mut rng = 0x1234_5678_9abc_def0_u64;
            {
                let tx = store.connection().unchecked_transaction().unwrap();
                {
                    let mut ko_stmt = tx
                        .prepare(
                            "INSERT INTO knowledge_object(knowledge_id,kind,state,head_revision,revision_no,created_at,updated_at)
                             VALUES (?1,'topic','active',?2,1,?3,?3)",
                        )
                        .unwrap();
                    let mut unit_stmt = tx
                        .prepare(
                            "INSERT INTO canonical_vector_unit(knowledge_id,revision_id,unit_kind,text,content_hash,updated_at)
                             VALUES (?1,?2,'topic','synthetic benchmark unit text body',?3,?4)",
                        )
                        .unwrap();
                    let mut vec_stmt = tx
                        .prepare(
                            "INSERT INTO canonical_search_vector(knowledge_id,revision_id,model,dim,embedding,content_hash,commit_seq,created_at)
                             VALUES (?1,?2,?3,?4,?5,?6,0,?7)",
                        )
                        .unwrap();
                    let mut floats = vec![0.0_f32; dim];
                    for i in 0..rows {
                        let kid = format!("kno_bench_{i:08}");
                        let rid = format!("rev_bench_{i:08}");
                        for f in &mut floats {
                            *f = next_rand_unit(&mut rng);
                        }
                        let blob = pack_f32(&floats);
                        ko_stmt.execute(rusqlite::params![kid, rid, now]).unwrap();
                        unit_stmt
                            .execute(rusqlite::params![kid, rid, hash, now])
                            .unwrap();
                        vec_stmt
                            .execute(rusqlite::params![
                                kid, rid, model, dim as i64, blob, hash, now
                            ])
                            .unwrap();
                    }
                }
                tx.commit().unwrap();
            }
            set_meta_on(store.connection(), "vector_model", model).unwrap();
            set_meta_on(store.connection(), "vector_dim", &dim.to_string()).unwrap();
            set_meta_on(store.connection(), "vector_state", "ready").unwrap();
            crate::retrieval::advance_retrieval_generation(store.connection()).unwrap();
            (Some(dir), store)
        };

        let model = meta_value_on(store.connection(), "vector_model")
            .unwrap()
            .expect("vector_model metadata must exist for benchmark");
        let dim: usize = meta_value_on(store.connection(), "vector_dim")
            .unwrap()
            .expect("vector_dim metadata must exist")
            .parse()
            .unwrap();
        assert_eq!(
            meta_value_on(store.connection(), "vector_state")
                .unwrap()
                .as_deref(),
            Some("ready"),
            "vector_state must be ready for benchmark"
        );

        // 30 query vectors sampled from real stored embeddings (cycled if corpus < 30).
        let raw_queries: Vec<Vec<u8>> = store
            .connection()
            .prepare(
                "SELECT v.embedding FROM canonical_search_vector v
                 JOIN knowledge_object ko ON ko.knowledge_id=v.knowledge_id
                   AND ko.head_revision=v.revision_id AND ko.state='active'
                 WHERE v.model=?1 AND v.dim=?2 ORDER BY v.knowledge_id LIMIT 30",
            )
            .unwrap()
            .query_map(rusqlite::params![model, dim as i64], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            !raw_queries.is_empty(),
            "benchmark needs at least one vector"
        );
        let queries: Vec<Vec<f32>> = (0..30)
            .map(|i| unpack_f32(&raw_queries[i % raw_queries.len()]))
            .collect();

        let index = VectorIndex::new(&store);
        let cold_start = Instant::now();
        let cold = index
            .search_for_provider(&queries[0], limit, &model, dim)
            .unwrap();
        let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;

        // Correctness gate: cached hits must be bit-identical to uncached SQL reference.
        let mut expected_uncached = Vec::with_capacity(30);
        for q in &queries {
            let cached = index.search_for_provider(q, limit, &model, dim).unwrap();
            let uncached = index
                .search_for_provider_uncached(q, limit, &model, dim)
                .unwrap();
            assert_bit_identical(&cached, &uncached);
            expected_uncached.push(uncached);
        }
        assert_eq!(cold.len(), expected_uncached[0].len());

        let mut cached_ms = Vec::with_capacity(30);
        for q in &queries {
            let start = Instant::now();
            let got =
                std::hint::black_box(index.search_for_provider(q, limit, &model, dim).unwrap());
            cached_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(got.len(), limit.min(expected_uncached[0].len()));
        }
        let mut uncached_ms = Vec::with_capacity(30);
        for q in &queries {
            let start = Instant::now();
            std::hint::black_box(
                index
                    .search_for_provider_uncached(q, limit, &model, dim)
                    .unwrap(),
            );
            uncached_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        for (q, uncached) in queries.iter().zip(expected_uncached.iter()) {
            let cached = index.search_for_provider(q, limit, &model, dim).unwrap();
            assert_bit_identical(&cached, uncached);
        }

        let (c_p50, c_p95, c_mean) = summarize(cached_ms);
        let (u_p50, u_p95, u_mean) = summarize(uncached_ms);
        println!("\n=== bench_vector_matrix_cache ===");
        println!("model={model} dim={dim} limit={limit} iterations=30");
        println!("uncached_full_sql : p50={u_p50:.3} ms  p95={u_p95:.3} ms  mean={u_mean:.3} ms");
        println!("matrix_cache_hit  : p50={c_p50:.3} ms  p95={c_p95:.3} ms  mean={c_mean:.3} ms");
        println!("cold_matrix_build : {cold_ms:.3} ms");
        println!(
            "speedup           : p50={:.1}x  mean={:.1}x",
            u_p50 / c_p50,
            u_mean / c_mean
        );
    }

    #[test]
    fn matrix_cache_concurrent_cold_miss_builds_once() {
        use std::sync::Barrier;
        let directory = tempfile::tempdir().unwrap();
        let mut setup = crate::Store::open(directory.path()).unwrap();
        let model = "single-flight-stampede-model";
        let dim = 8_usize;
        let vectors: Vec<Vec<f32>> = (0..1200)
            .map(|i| vec![(i % 7 + 1) as f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0])
            .collect();
        seed_active_vectors(&mut setup, model, dim, &vectors, model);
        let path = directory.path().to_path_buf();
        drop(setup);

        let builds_before = matrix_cache_build_count_for(model);
        let barrier = Arc::new(Barrier::new(8));
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for t in 0..8 {
                let b = Arc::clone(&barrier);
                let p = path.clone();
                handles.push(scope.spawn(move || {
                    let store = crate::Store::open(&p).unwrap();
                    let idx = VectorIndex::new(&store);
                    let q = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
                    b.wait();
                    idx.search_for_provider(&q, 10 + (t % 3), model, dim)
                        .unwrap()
                }));
            }
            for h in handles {
                let out = h.join().unwrap();
                assert!(!out.is_empty());
            }
        });
        let builds_after = matrix_cache_build_count_for(model);
        assert_eq!(
            builds_after - builds_before,
            1,
            "cold concurrent miss must build matrix exactly once, got delta {}",
            builds_after - builds_before
        );
    }

    #[test]
    fn is_usable_matches_full_state_across_lifecycle_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let model = "usable-eq-model";
        let dim = 4_usize;
        let provider = Some((model.to_owned(), dim));
        assert!(!is_usable(&store, None).unwrap());
        assert!(!is_usable(&store, provider.clone()).unwrap());
        seed_active_vectors(
            &mut store,
            model,
            dim,
            &[vec![1.0, 0.0, 0.0, 0.0], vec![0.0, 2.0, 0.0, 0.0]],
            "useed",
        );
        let st = state(&store, provider.clone()).unwrap();
        assert!(st.usable);
        assert!(is_usable(&store, provider.clone()).unwrap());
        assert_eq!(
            is_usable(&store, Some(("other-model".into(), dim))).unwrap(),
            state(&store, Some(("other-model".into(), dim)))
                .unwrap()
                .usable
        );
        mark_stale(&store).unwrap();
        assert!(!is_usable(&store, provider.clone()).unwrap());
        assert_eq!(
            is_usable(&store, provider.clone()).unwrap(),
            state(&store, provider.clone()).unwrap().usable
        );
    }

    #[test]
    fn coverage_ignores_non_head_outdated_units() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        let model = "cov-target-model";
        let dim = 4_usize;
        seed_active_vectors(
            &mut store,
            model,
            dim,
            &[vec![1.0, 0.0, 0.0, 0.0], vec![0.0, 1.0, 0.0, 0.0]],
            "covt",
        );
        let idx = VectorIndex::new(&store);
        let c1 = idx.coverage().unwrap();
        assert_eq!(c1["total"], 2);
        assert_eq!(c1["embedded"], 2);
        assert_eq!(c1["pending"], 0);

        // Unit row with outdated revision_id != head_revision: excluded from target units,
        // must NOT inflate total or pending (matches backfill TARGET_UNITS_JOIN semantics).
        let (kid1, head_rev1): (String, String) = store.connection().query_row(
            "SELECT knowledge_id, head_revision FROM knowledge_object WHERE state='active' ORDER BY knowledge_id LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        store
            .connection()
            .execute(
                "UPDATE canonical_vector_unit SET revision_id=?2 WHERE knowledge_id=?1",
                rusqlite::params![kid1, format!("rev_stale_{head_rev1}")],
            )
            .unwrap();
        let c2 = idx.coverage().unwrap();
        assert_eq!(
            c2["total"], 1,
            "stale non-head unit row must not count in target total: {c2}"
        );
        assert_eq!(c2["embedded"], 1);
        assert_eq!(c2["pending"], 0);

        // Genuine missing vector on an active head unit row must still be reported as pending=1.
        store
            .connection()
            .execute(
                "DELETE FROM canonical_search_vector WHERE knowledge_id<>?1",
                rusqlite::params![kid1],
            )
            .unwrap();
        // Re-align kid1 unit row back to its head so its missing vector counts as real backlog.
        store
            .connection()
            .execute(
                "UPDATE canonical_vector_unit SET revision_id=?2 WHERE knowledge_id=?1",
                rusqlite::params![kid1, head_rev1],
            )
            .unwrap();
        let c3 = idx.coverage().unwrap();
        assert_eq!(c3["total"], 2);
        assert_eq!(
            c3["pending"], 1,
            "genuine missing vector on active head must count as pending: {c3}"
        );
    }
}

/// Metadata for one row of a pooled vector matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEntry {
    pub knowledge_id: String,
    pub revision_id: String,
    pub title: String,
    pub kind: String,
}

/// Candidate input used to assemble a pool matrix.
pub struct PoolVectorInput<'a> {
    pub knowledge_id: &'a str,
    pub revision_id: &'a str,
    pub title: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
}

/// Contiguous exact-cosine matrix for one recall pool snapshot.
pub struct PoolVectorMatrix {
    pub pool: String,
    pub model: String,
    pub dim: usize,
    pub generation: u64,
    pub rows: usize,
    pub data: Vec<f32>,
    pub norms: Vec<f64>,
    pub has_vector: Vec<bool>,
    pub entries: Vec<PoolEntry>,
}

impl PoolVectorMatrix {
    /// Exact cosine scores keyed by `knowledge_id` (0.0 for rows without a vector).
    pub fn scores_for_query(&self, query: &[f32]) -> Result<HashMap<String, f64>> {
        validate_vector_values(query, self.dim, "query")?;
        let mut norm_a = 0.0_f64;
        for value in query {
            let left = f64::from(*value);
            norm_a += left * left;
        }
        let norm_a_sqrt = norm_a.sqrt();
        let mut scores = HashMap::with_capacity(self.rows);
        for row in 0..self.rows {
            let start = row * self.dim;
            let score = if self.has_vector[row] {
                cosine_row_with_norms(
                    query,
                    &self.data[start..start + self.dim],
                    norm_a,
                    norm_a_sqrt,
                    self.norms[row],
                    self.norms[row] == 0.0,
                )
            } else {
                0.0
            };
            if !score.is_finite() {
                return Err(EngineError::InvalidData(
                    "pool vector produced a non-finite cosine score".into(),
                ));
            }
            scores.insert(self.entries[row].knowledge_id.clone(), score);
        }
        Ok(scores)
    }
}

type PoolMatrixSlot = (String, String, String, usize);
type PoolMatrixInit = std::sync::OnceLock<std::result::Result<Arc<PoolVectorMatrix>, String>>;

#[derive(Clone, PartialEq, Eq)]
struct PoolMatrixCacheKey {
    db_path: String,
    pool: String,
    provider_model: String,
    provider_dim: usize,
    generation: u64,
    vector_model: Option<String>,
    vector_dim: Option<String>,
    vector_state: Option<String>,
    candidate_fingerprint: u64,
}

struct PoolMatrixCacheEntry {
    key: PoolMatrixCacheKey,
    matrix: Arc<PoolMatrixInit>,
}

/// Max distinct `(db_path, pool, model, dim)` pool matrix slots held process-wide.
const MAX_POOL_MATRIX_SLOTS: usize = 64;

fn pool_matrix_cache() -> &'static Mutex<HashMap<PoolMatrixSlot, PoolMatrixCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PoolMatrixSlot, PoolMatrixCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn pool_matrix_test_builds() -> &'static Mutex<HashMap<String, usize>> {
    static COUNTS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_pool_matrix_build(pool: &str, model: &str) {
    let _ = (pool, model);
    #[cfg(test)]
    {
        let map = pool_matrix_test_builds();
        let mut counts = map.lock().unwrap_or_else(PoisonError::into_inner);
        *counts.entry(format!("{pool}|{model}")).or_insert(0) += 1;
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3_u64);
    }
    hash
}

fn pool_candidate_fingerprint(inputs: &[PoolVectorInput<'_>]) -> u64 {
    // Order-independent fold (commutative addition mod 2^64) of per-row hashes.
    let mut acc = (inputs.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15_u64);
    for input in inputs {
        let h_id = fnv1a64(input.knowledge_id.as_bytes());
        let h_rev = fnv1a64(input.revision_id.as_bytes()).rotate_left(17);
        let h_txt = fnv1a64(input.text.as_bytes()).rotate_left(37);
        let mixed = (h_id ^ h_rev ^ h_txt).wrapping_mul(0x9e37_79b9_7f4a_7c15_u64);
        acc = acc.wrapping_add(mixed.rotate_left(11));
    }
    acc
}

fn pool_matrix_cache_key(
    connection: &Connection,
    pool_label: &str,
    provider_model: &str,
    provider_dim: usize,
    inputs: &[PoolVectorInput<'_>],
) -> Result<PoolMatrixCacheKey> {
    let base = matrix_cache_key(connection, provider_model, provider_dim, pool_label)?;
    Ok(PoolMatrixCacheKey {
        db_path: base.db_path,
        pool: base.pool,
        provider_model: base.provider_model,
        provider_dim: base.provider_dim,
        generation: base.generation,
        vector_model: base.vector_model,
        vector_dim: base.vector_dim,
        vector_state: base.vector_state,
        candidate_fingerprint: pool_candidate_fingerprint(inputs),
    })
}

#[inline]
fn vector_norm_sqrt(embedding: &[f32]) -> f64 {
    let mut norm = 0.0_f64;
    for value in embedding {
        let right = f64::from(*value);
        norm += right * right;
    }
    norm.sqrt()
}

fn build_pool_matrix(
    connection: &Connection,
    key: &PoolMatrixCacheKey,
    inputs: &[PoolVectorInput<'_>],
    embed_missing: Option<&dyn crate::model::Embedder>,
) -> Result<PoolVectorMatrix> {
    let mut ordered: Vec<&PoolVectorInput<'_>> = inputs.iter().collect();
    ordered.sort_by(|a, b| {
        a.knowledge_id
            .cmp(b.knowledge_id)
            .then_with(|| a.revision_id.cmp(b.revision_id))
    });
    ordered.dedup_by(|a, b| a.knowledge_id == b.knowledge_id);
    let candidate_ids: std::collections::HashSet<&str> =
        ordered.iter().map(|input| input.knowledge_id).collect();

    // Reuse active-head stored vectors when present and consistent with unit hashes.
    let mut stored: HashMap<(String, String), Vec<f32>> = HashMap::new();
    if !candidate_ids.is_empty() {
        let mut statement = connection.prepare(
            "SELECT v.knowledge_id,v.revision_id,v.embedding
             FROM canonical_search_vector v
             JOIN knowledge_object ko ON ko.knowledge_id=v.knowledge_id
               AND ko.head_revision=v.revision_id AND ko.state='active'
             LEFT JOIN canonical_vector_unit u ON u.knowledge_id=v.knowledge_id
               AND u.revision_id=v.revision_id
             WHERE v.model=?1 AND v.dim=?2
               AND (u.knowledge_id IS NULL OR u.content_hash=v.content_hash)",
        )?;
        let rows = statement.query_map(
            rusqlite::params![key.provider_model, key.provider_dim as i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )?;
        for row in rows {
            let (knowledge_id, revision_id, blob) = row?;
            if !candidate_ids.contains(knowledge_id.as_str()) || blob.len() != key.provider_dim * 4
            {
                continue;
            }
            stored.insert((knowledge_id, revision_id), unpack_f32(&blob));
        }
    }

    let rows = ordered.len();
    let dim = key.provider_dim;
    let mut data = vec![0.0_f32; rows * dim];
    let mut norms = vec![0.0_f64; rows];
    let mut has_vector = vec![false; rows];
    let mut entries = Vec::with_capacity(rows);
    let mut missing: Vec<(usize, &str)> = Vec::new();

    for (idx, input) in ordered.iter().enumerate() {
        entries.push(PoolEntry {
            knowledge_id: input.knowledge_id.to_owned(),
            revision_id: input.revision_id.to_owned(),
            title: input.title.to_owned(),
            kind: input.kind.to_owned(),
        });
        let lookup_key = (input.knowledge_id.to_owned(), input.revision_id.to_owned());
        if let Some(embedding) = stored.get(&lookup_key) {
            if validate_vector_values(embedding, dim, "pool active embedding").is_ok() {
                let norm_sqrt = vector_norm_sqrt(embedding);
                data[idx * dim..(idx + 1) * dim].copy_from_slice(embedding);
                norms[idx] = norm_sqrt;
                has_vector[idx] = true;
                continue;
            }
        }
        missing.push((idx, input.text));
    }

    if !missing.is_empty() {
        if let Some(embedder) = embed_missing {
            for chunk in missing.chunks(64) {
                let texts: Vec<String> = chunk.iter().map(|(_, text)| (*text).to_owned()).collect();
                let vectors = embedder.embed(&texts)?;
                if vectors.len() != texts.len() {
                    return Err(EngineError::InvalidData(format!(
                        "pool embedder returned {} vectors for {} texts",
                        vectors.len(),
                        texts.len()
                    )));
                }
                for ((row_idx, _), embedding) in chunk.iter().zip(vectors.iter()) {
                    validate_vector_values(embedding, dim, "pool missing-text embedding")?;
                    let norm_sqrt = vector_norm_sqrt(embedding);
                    data[*row_idx * dim..(*row_idx + 1) * dim].copy_from_slice(embedding);
                    norms[*row_idx] = norm_sqrt;
                    has_vector[*row_idx] = true;
                }
            }
        }
    }

    Ok(PoolVectorMatrix {
        pool: key.pool.clone(),
        model: key.provider_model.clone(),
        dim,
        generation: key.generation,
        rows,
        data,
        norms,
        has_vector,
        entries,
    })
}

/// Score `inputs` against `query` for one pool using cached `(db_path, pool, model, dim)` matrix.
pub fn pooled_semantic_scores(
    connection: &Connection,
    pool_label: &str,
    inputs: &[PoolVectorInput<'_>],
    query: &[f32],
    provider_model: &str,
    provider_dim: usize,
    embed_missing: Option<&dyn crate::model::Embedder>,
) -> Result<HashMap<String, f64>> {
    validate_vector_values(query, provider_dim, "query")?;
    let key = pool_matrix_cache_key(connection, pool_label, provider_model, provider_dim, inputs)?;
    let slot: PoolMatrixSlot = (
        key.db_path.clone(),
        key.pool.clone(),
        key.provider_model.clone(),
        key.provider_dim,
    );
    if inputs.len() > MAX_CACHED_VECTOR_ROWS {
        // Oversized corpora never enter the global cache; score an ephemeral matrix.
        let matrix = build_pool_matrix(connection, &key, inputs, embed_missing)?;
        return matrix.scores_for_query(query);
    }

    let cell: Arc<PoolMatrixInit> = {
        let mut cache = pool_matrix_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = cache.get(&slot).filter(|entry| entry.key == key) {
            Arc::clone(&existing.matrix)
        } else {
            if cache.len() >= MAX_POOL_MATRIX_SLOTS && !cache.contains_key(&slot) {
                if let Some(victim) = cache.keys().next().cloned() {
                    cache.remove(&victim);
                }
            }
            let fresh = Arc::new(PoolMatrixInit::new());
            cache.insert(
                slot.clone(),
                PoolMatrixCacheEntry {
                    key: key.clone(),
                    matrix: Arc::clone(&fresh),
                },
            );
            fresh
        }
    };
    let built = cell.get_or_init(|| {
        let r = build_pool_matrix(connection, &key, inputs, embed_missing).map(Arc::new);
        record_pool_matrix_build(pool_label, provider_model);
        r.map_err(|error| format!("{error}"))
    });
    let matrix = match built {
        Ok(matrix) => Arc::clone(matrix),
        Err(message) => {
            let mut cache = pool_matrix_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cache
                .get(&slot)
                .is_some_and(|entry| Arc::ptr_eq(&entry.matrix, &cell))
            {
                cache.remove(&slot);
            }
            return Err(EngineError::InvalidData(message.clone()));
        }
    };
    // `pool` is a slot label, never part of the G consistency comparison.
    if crate::retrieval::retrieval_generation(connection)? != key.generation {
        let mut cache = pool_matrix_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache
            .get(&slot)
            .is_some_and(|entry| Arc::ptr_eq(&entry.matrix, &cell))
        {
            cache.remove(&slot);
        }
    }
    matrix.scores_for_query(query)
}

#[cfg(test)]
fn pool_matrix_cache_build_count_for(pool: &str, model: &str) -> usize {
    pool_matrix_test_builds()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&format!("{pool}|{model}"))
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
fn pool_matrix_cache_slot_count_for_model(model: &str, dim: usize) -> usize {
    pool_matrix_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .filter(|entry| entry.key.provider_model == model && entry.key.provider_dim == dim)
        .count()
}

#[cfg(test)]
mod pool_matrix_tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::CanonicalPayload;

    struct MockBigramEmbedder {
        dim: usize,
        fail: bool,
    }

    impl MockBigramEmbedder {
        fn vec_for(&self, text: &str) -> Vec<f32> {
            use std::hash::{Hash, Hasher};
            let mut v = vec![0.0_f32; self.dim];
            let chars: Vec<char> = text.to_lowercase().chars().collect();
            for window in chars.windows(2) {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                window.hash(&mut h);
                let idx = (h.finish() % self.dim as u64) as usize;
                v[idx] += 1.0;
            }
            v
        }
    }

    impl crate::model::Embedder for MockBigramEmbedder {
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            if self.fail {
                return Err(EngineError::InvalidData("mock embedder outage".into()));
            }
            Ok(texts.iter().map(|t| self.vec_for(t)).collect())
        }

        fn model(&self) -> &str {
            "mock-bigram"
        }

        fn dim(&self) -> usize {
            self.dim
        }
    }

    #[test]
    fn pooled_matrix_reuses_active_vectors_bit_identically() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        let model = "pool-fact-bit";
        let dim = 4_usize;
        let vectors = vec![
            vec![1.0, 2.0, 3.0, 4.0],
            vec![4.0, 0.5, -1.0, 2.0],
            vec![-1.0, -2.0, 1.5, 0.25],
        ];
        let seeded =
            super::tests::seed_active_vectors(&mut store, model, dim, &vectors, "fact-bit");
        let units = VectorIndex::new(&store).collect_units().unwrap();
        assert_eq!(units.len(), seeded.len());
        let inputs: Vec<PoolVectorInput<'_>> = units
            .iter()
            .map(|u| PoolVectorInput {
                knowledge_id: u.knowledge_id.as_str(),
                revision_id: u.revision_id.as_str(),
                title: u.text.as_str(),
                kind: u.unit_kind.as_str(),
                text: u.text.as_str(),
            })
            .collect();
        let query = [0.7, -0.3, 1.1, 2.2];
        let scores = pooled_semantic_scores(
            store.connection(),
            "fact",
            &inputs,
            &query,
            model,
            dim,
            None,
        )
        .unwrap();
        assert_eq!(scores.len(), seeded.len());
        for (idx, (kid, _)) in seeded.iter().enumerate() {
            let got = scores[kid.as_str()];
            let expected = cosine_similarity(&query, &vectors[idx]);
            assert_eq!(
                got.to_bits(),
                expected.to_bits(),
                "score for {kid} not bit-identical: {got} vs {expected}"
            );
        }
    }

    #[test]
    fn pooled_matrix_embeds_missing_pool_items_and_caches_per_pool() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(directory.path()).unwrap();
        let model = "pool-nonfact-embed";
        let dim = 256_usize;
        let mock = MockBigramEmbedder { dim, fail: false };

        let mut proc_inputs = Vec::new();
        for (idx, (title, trigger)) in [
            ("数据库回滚流程", "数据库回滚失败时需要恢复备份并校验连接"),
            ("蛋糕烘焙步骤", "烤箱预热到一百八十度后烘烤面包甜点"),
        ]
        .into_iter()
        .enumerate()
        {
            let receipt = CanonicalEngine::new(&mut store)
                .publish(
                    KnowledgeId::new(),
                    CanonicalPayload::Procedure(gswiki_domain::ProcedurePayload {
                        title: title.into(),
                        trigger_signals: vec![trigger.into()],
                        preconditions: vec![],
                        mode: gswiki_domain::ProcedureMode::WorkflowHint,
                        steps: vec![],
                        param_schema: serde_json::json!({}),
                        divergence_rules: vec![],
                        verifier_ref: None,
                        valid_env_hash: None,
                    }),
                    None,
                    CommandControl::new("pool-test", "publish", &format!("proc-{idx}")),
                )
                .unwrap();
            proc_inputs.push((
                receipt.affected_objects[0].as_str().to_owned(),
                receipt.head_revisions[0].revision_id.as_str().to_owned(),
                title.to_owned(),
                format!("{title} {trigger}"),
            ));
        }

        let q_text = "数据库回滚失败恢复连接";
        let q_vec = mock.vec_for(q_text);
        let build_inputs: Vec<PoolVectorInput<'_>> = proc_inputs
            .iter()
            .map(|(kid, rid, title, body)| PoolVectorInput {
                knowledge_id: kid,
                revision_id: rid,
                title: title.as_str(),
                kind: "procedure",
                text: body.as_str(),
            })
            .collect();
        let before_builds = pool_matrix_cache_build_count_for("procedure", model);
        let scores1 = pooled_semantic_scores(
            store.connection(),
            "procedure",
            &build_inputs,
            &q_vec,
            model,
            dim,
            Some(&mock),
        )
        .unwrap();
        assert_eq!(
            pool_matrix_cache_build_count_for("procedure", model) - before_builds,
            1
        );
        assert_eq!(scores1.len(), 2);
        let s_match = scores1[&proc_inputs[0].0];
        let s_unrelated = scores1[&proc_inputs[1].0];
        assert!(
            s_match > s_unrelated,
            "related procedure must score higher: {s_match} vs {s_unrelated}"
        );

        let scores2 = pooled_semantic_scores(
            store.connection(),
            "procedure",
            &build_inputs,
            &q_vec,
            model,
            dim,
            Some(&mock),
        )
        .unwrap();
        assert_eq!(
            pool_matrix_cache_build_count_for("procedure", model) - before_builds,
            1,
            "must cache hit"
        );
        assert_eq!(scores2[&proc_inputs[0].0].to_bits(), s_match.to_bits());

        // Another pool label on same model/dim occupies a distinct slot.
        let policy_body = "未经确认不得修改生产数据库配置";
        let policy_inputs = [PoolVectorInput {
            knowledge_id: "kno_policy_pool_test",
            revision_id: "rev_policy_pool_test",
            title: "生产变更红线",
            kind: "policy",
            text: policy_body,
        }];
        pooled_semantic_scores(
            store.connection(),
            "policy_pref",
            &policy_inputs,
            &q_vec,
            model,
            dim,
            Some(&mock),
        )
        .unwrap();
        assert_eq!(pool_matrix_cache_slot_count_for_model(model, dim), 2);
    }

    #[test]
    fn pooled_matrix_failure_does_not_poison_cache() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::open(directory.path()).unwrap();
        let dim = 64_usize;
        let failing = MockBigramEmbedder { dim, fail: true };
        let good = MockBigramEmbedder { dim, fail: false };
        let inputs = [PoolVectorInput {
            knowledge_id: "kno_pool_retry",
            revision_id: "rev_pool_retry",
            title: "回滚步骤",
            kind: "procedure",
            text: "执行数据库回滚步骤",
        }];
        let q_vec = good.vec_for("数据库回滚");
        let first = pooled_semantic_scores(
            store.connection(),
            "procedure",
            &inputs,
            &q_vec,
            "pool-retry-model",
            dim,
            Some(&failing),
        );
        assert!(
            first.is_err(),
            "embedder outage must surface error to caller"
        );
        assert_eq!(
            pool_matrix_cache_slot_count_for_model("pool-retry-model", dim),
            0,
            "failed build must be evicted from pool matrix cache"
        );

        let retry = pooled_semantic_scores(
            store.connection(),
            "procedure",
            &inputs,
            &q_vec,
            "pool-retry-model",
            dim,
            Some(&good),
        );
        assert!(
            retry.is_ok(),
            "failed cache cell must be evicted so retry succeeds"
        );
        assert!(retry.unwrap()["kno_pool_retry"] > 0.0);
    }
}
