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

impl<'a> VectorIndex<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Collect the text that should represent each knowledge object.
    pub fn collect_units(&self) -> Result<Vec<VectorUnit>> {
        let mut units = Vec::new();
        self.collect_assertion_units(&mut units)?;
        self.collect_named_units(&mut units)?;
        Ok(units)
    }

    fn collect_assertion_units(&self, units: &mut Vec<VectorUnit>) -> Result<()> {
        let mut statement = self.store.connection().prepare(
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
                revision_id: RevisionId::from_value(revision_id)
                    .map_err(EngineError::InvalidData)?,
                unit_kind: "assertion".into(),
                text: text.to_owned(),
            });
        }
        Ok(())
    }

    fn collect_named_units(&self, units: &mut Vec<VectorUnit>) -> Result<()> {
        let mut statement = self.store.connection().prepare(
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
                revision_id: RevisionId::from_value(revision_id)
                    .map_err(EngineError::InvalidData)?,
                unit_kind: kind,
                text: parts.join(" · "),
            });
        }
        Ok(())
    }

    /// Persist the embedding text for every object.
    pub fn rebuild_units(&self) -> Result<u64> {
        let units = self.collect_units()?;
        let now = chrono::Utc::now().to_rfc3339();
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
        transaction.commit()?;
        Ok(units.len() as u64)
    }

    /// Objects with no vector, or whose embedding text changed.
    ///
    /// Topics sort first, then concepts, then assertions: a partial index is far
    /// more useful for mining when the short, definitional objects are covered.
    pub fn pending_units(&self, limit: usize) -> Result<Vec<VectorUnit>> {
        let mut statement = self.store.connection().prepare(
            "SELECT u.knowledge_id, u.revision_id, u.unit_kind, u.text
             FROM canonical_vector_unit u
             LEFT JOIN canonical_search_vector v ON v.knowledge_id = u.knowledge_id
             WHERE v.knowledge_id IS NULL OR v.content_hash <> u.content_hash
             ORDER BY
               CASE u.unit_kind WHEN 'topic' THEN 0 WHEN 'concept' THEN 1 ELSE 2 END,
               u.knowledge_id
             LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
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

    /// Embed up to `limit` pending units and report how many remain.
    ///
    /// Returns after each bounded batch so the caller stays responsive and a
    /// crash loses at most one batch.
    pub fn backfill(
        &self,
        embedder: &dyn crate::model::Embedder,
        limit: usize,
    ) -> Result<BackfillProgress> {
        let units = self.pending_units(limit.clamp(1, BACKFILL_CHUNK))?;
        let mut embedded = 0_u64;
        if !units.is_empty() {
            let texts: Vec<String> = units.iter().map(|unit| unit.text.clone()).collect();
            let embeddings = embedder.embed(&texts)?;
            if embeddings.len() != units.len() {
                return Err(EngineError::InvalidData(format!(
                    "provider returned {} vectors for {} units",
                    embeddings.len(),
                    units.len()
                )));
            }
            let transaction = self.store.connection().unchecked_transaction()?;
            for (unit, embedding) in units.iter().zip(embeddings.iter()) {
                let hash = ContentHash::from_bytes(unit.text.as_bytes());
                self.upsert_embedding_in(
                    &transaction,
                    &unit.knowledge_id,
                    &unit.revision_id,
                    embedding,
                    &hash,
                    embedder.model(),
                )?;
                embedded += 1;
            }
            transaction.commit()?;
        }
        let remaining: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM canonical_vector_unit u
             LEFT JOIN canonical_search_vector v ON v.knowledge_id = u.knowledge_id
             WHERE v.knowledge_id IS NULL OR v.content_hash <> u.content_hash",
            [],
            |row| row.get(0),
        )?;
        Ok(BackfillProgress {
            embedded,
            remaining: remaining.max(0) as u64,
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
        let mut statement = self.store.connection().prepare(
            "SELECT u.unit_kind,
                    COUNT(*) AS total,
                    SUM(CASE WHEN v.knowledge_id IS NOT NULL
                              AND v.content_hash = u.content_hash THEN 1 ELSE 0 END) AS embedded
             FROM canonical_vector_unit u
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
        let mut statement = self
            .store
            .connection()
            .prepare("SELECT knowledge_id, revision_id, embedding FROM canonical_search_vector")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            let (knowledge_id, revision_id, blob) = row?;
            let Some(revision_id) = revision_id else {
                continue;
            };
            let embedding = unpack_f32(&blob);
            if embedding.len() != query.len() {
                continue;
            }
            let score = cosine_similarity(query, &embedding);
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
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        candidates.truncate(limit);
        Ok(candidates)
    }

    pub fn upsert_embedding(
        &self,
        knowledge_id: &KnowledgeId,
        revision_id: &RevisionId,
        embedding: &[f32],
        content_hash: &ContentHash,
        model: &str,
    ) -> Result<()> {
        self.upsert_embedding_in(
            self.store.connection(),
            knowledge_id,
            revision_id,
            embedding,
            content_hash,
            model,
        )
    }

    fn upsert_embedding_in(
        &self,
        connection: &rusqlite::Connection,
        knowledge_id: &KnowledgeId,
        revision_id: &RevisionId,
        embedding: &[f32],
        content_hash: &ContentHash,
        model: &str,
    ) -> Result<()> {
        let blob = pack_f32(embedding);
        connection.execute(
            "INSERT INTO canonical_search_vector(
                knowledge_id, revision_id, model, dim, embedding, content_hash, commit_seq, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,0,?7)
             ON CONFLICT(knowledge_id) DO UPDATE SET
                revision_id = excluded.revision_id,
                embedding = excluded.embedding,
                content_hash = excluded.content_hash,
                model = excluded.model,
                dim = excluded.dim,
                created_at = excluded.created_at",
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
        Ok(())
    }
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

fn meta_value(store: &Store, key: &str) -> Option<String> {
    store
        .connection()
        .query_row(
            "SELECT value FROM canonical_search_meta WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .ok()
}

fn set_meta(store: &Store, key: &str, value: &str) -> Result<()> {
    store.connection().execute(
        "INSERT INTO canonical_search_meta(key,value) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// Record which provider produced the current vectors.
pub fn record_index_identity(store: &Store, model: &str, dim: usize, inserted: u64) -> Result<()> {
    set_meta(store, "vector_model", model)?;
    set_meta(store, "vector_dim", &dim.to_string())?;
    set_meta(store, "vector_state", "ready")?;
    set_meta(store, "vector_refreshed", &inserted.to_string())?;
    Ok(())
}

/// Mark the index stale, e.g. after the embedding configuration changed.
pub fn mark_stale(store: &Store) -> Result<()> {
    set_meta(store, "vector_state", "stale")
}

/// Resolve the current lifecycle against the active provider.
pub fn state(store: &Store, provider: Option<(String, usize)>) -> Result<VectorState> {
    let vectors: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM canonical_search_vector",
        [],
        |row| row.get(0),
    )?;
    let index_model = meta_value(store, "vector_model");
    let index_dim = meta_value(store, "vector_dim").and_then(|value| value.parse().ok());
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
    let matches =
        index_model.as_deref() == Some(provider_model.as_str()) && index_dim == Some(provider_dim);
    let lifecycle = if vectors == 0 {
        VectorLifecycle::Empty
    } else if matches {
        VectorLifecycle::Ready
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
}
