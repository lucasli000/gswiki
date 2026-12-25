use crate::memory_event::{MemoryScope, RecallStatus};
use crate::{
    ArtifactStore, CandidateArtifactManifest, CandidateBatch, CandidateRecord, CandidateStatus,
    CaptureMode, EngineError, ExecutionEvent, ExecutionRecord, InteractionKind, Result, Store,
};
use chrono::Utc;
use gswiki_domain::{
    ArtifactId, ArtifactRef, AuditManifest, AuditStatus, CanonicalPayload, ContentHash,
    CoverageStatus, DecisionId, EvidenceSet, KnowledgeId, KnowledgeItem, KnowledgeSlice,
    OperationEnvelope, OperationId, OutputDetail, QuerySpec, RevisionId, SliceCoverage, SnapshotId,
    SnapshotSelector, StageSummary, TraceId, TraceSummary,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FusedCandidate {
    pub knowledge_id: KnowledgeId,
    pub revision_id: RevisionId,
    /// Final ranker score used for ordering; may include dimension adjustments.
    pub score: f64,
    /// Raw weighted RRF before any ranker/dimension adjustment.
    #[serde(default)]
    pub relevance: f64,
    /// Raw RRF contributed only by exact/fts5/vector CandidateRecords.
    #[serde(default)]
    pub direct_relevance: f64,
    /// Unique CandidateRecord routes that produced the raw RRF.
    #[serde(default)]
    pub match_routes: Vec<String>,
    pub occurrence_ids: Vec<String>,
}

/// Which ranking function turns fused candidates into the result order.
///
/// Two are kept side by side because the choice is measured, not assumed. `Rrf` is the
/// weighted reciprocal-rank fusion, `Activation` re-ranks by the six retrieval dimensions
/// (trust, usage, recency, domain fit, spread, duplicate suppression).
/// `GSWIKI_RANKER=rrf|activation|fusion` selects one. `fusion` is the default: it keeps
/// the weighted RRF score as the relevance base and applies the six dimensions as a
/// bounded modulation, so trust can settle near-ties without inverting relevance.
/// `rrf` is the relevance-only baseline; `activation` keeps the original unbounded
/// multiplication for comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ranker {
    Rrf,
    Activation,
    Fusion,
}

impl Ranker {
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("rrf") => Self::Rrf,
            Some(value) if value.eq_ignore_ascii_case("activation") => Self::Activation,
            Some(value) if value.eq_ignore_ascii_case("fusion") => Self::Fusion,
            Some(other) if !other.is_empty() => {
                eprintln!("gswiki: unknown GSWIKI_RANKER={other}; using fusion");
                Self::Fusion
            }
            _ => Self::Fusion,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("GSWIKI_RANKER").ok().as_deref())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rrf => "rrf",
            Self::Activation => "activation",
            Self::Fusion => "fusion",
        }
    }
}

/// How far the derived search index trails the canonical commit.
///
/// A read that returns workers-from-an-older-commit is allowed; pretending it is current
/// is not. Callers that need exact freshness can compare the two commits.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Staleness {
    pub canonical_commit: u64,
    pub index_commit: u64,
    pub pending_events: u64,
    pub dead_events: u64,
}

impl Staleness {
    pub fn is_stale(&self) -> bool {
        self.index_commit < self.canonical_commit
    }
}

/// Everything `search_compute` produced but deliberately did not write to SQLite.
/// `persist_audit` replays these writes on the single writer in one short lock.
#[derive(Debug, Clone)]
pub struct SearchAudit {
    pub manifest: AuditManifest,
    /// Every compute carries the complete chain so a cached result can repair a
    /// missing durable decision without depending on canonical_search_chain.
    pub chain: SearchChain,
    pub cache_chain: bool,
    pub attachments: Vec<(&'static str, ArtifactRef)>,
    pub run: (QuerySpec, ContentHash, KnowledgeSlice, TraceSummary),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchOutcome {
    pub operation_id: OperationId,
    /// Logical identity derived from the chain key, shared by cold computes and pages.
    /// `operation_id` still identifies this invocation's own audit operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<DecisionId>,
    /// Epoch captured by this chain, never the store's current epoch during pagination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_state_epoch: Option<u64>,
    /// `None` is legacy-unscoped; `Some(global)` is a distinct scoped request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_scope: Option<MemoryScope>,
    pub snapshot_id: SnapshotId,
    pub slice: KnowledgeSlice,
    pub evidence: EvidenceSet,
    pub candidate_root: ArtifactRef,
    pub fusion_root: ArtifactRef,
    pub trace: TraceSummary,
    pub audit_status: AuditStatus,
    pub cache: String,
    /// Derived-index freshness, so a caller can tell a current answer from a lagging one.
    #[serde(default)]
    pub staleness: Staleness,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SearchDocument {
    knowledge_id: KnowledgeId,
    revision_id: RevisionId,
    kind: String,
    title: String,
    summary: String,
    search_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchChain {
    snapshot_id: SnapshotId,
    /// Epoch-independent request identity. Scoped requests include normalized scope.
    query_hash: String,
    /// Full cache/storage key for v3 chains; absent in the legacy v2 wire format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chain_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format_version: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rank_state_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_scope: Option<MemoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ranked_at: Option<chrono::DateTime<Utc>>,
    /// Provider degradation is request-local: return the lexical result, but never
    /// retain it as a healthy chain that would suppress the provider retry.
    #[serde(default)]
    degraded: bool,
    /// Recall status at decision time, used only to reproduce original page packing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision_recall_statuses: Option<BTreeMap<String, String>>,
    /// Audit operation that generated this chain; not its logical decision identity.
    original_operation_id: OperationId,
    candidate_root: ArtifactRef,
    fusion_root: ArtifactRef,
    documents: Vec<SearchDocument>,
    fused: Vec<FusedCandidate>,
    candidate_records: u64,
    indexed_documents: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SearchCursor {
    snapshot_id: SnapshotId,
    query_hash: String,
    offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision_id: Option<DecisionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chain_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format_version: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_scope: Option<MemoryScope>,
}

const SCOPED_CHAIN_FORMAT_VERSION: u8 = 3;
const GENERATION_CHAIN_FORMAT_VERSION: u8 = 4;
type FilteredFused = (Vec<FusedCandidate>, Option<BTreeMap<String, String>>);

#[derive(Clone)]
struct ChainIdentity {
    request_hash: ContentHash,
    chain_key: Option<ContentHash>,
    format_version: Option<u8>,
    rank_state_epoch: Option<u64>,
    memory_scope: Option<MemoryScope>,
    ranked_at: Option<chrono::DateTime<Utc>>,
    ranker: Ranker,
}

impl ChainIdentity {
    fn new(
        static_hash: ContentHash,
        scope: Option<MemoryScope>,
        epoch: u64,
        generation: u64,
        ranker: Ranker,
        activation_ranked_at: Option<chrono::DateTime<Utc>>,
    ) -> Result<Self> {
        let scope = scope
            .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
            .transpose()?;
        let request_hash = request_hash_for_scope(&static_hash, scope.as_ref())?;
        let activation_ranked_at =
            (ranker == Ranker::Activation).then(|| activation_ranked_at.unwrap_or_else(Utc::now));
        let is_v4 = generation > 0 || activation_ranked_at.is_some();
        let is_v3 = !is_v4 && (scope.is_some() || epoch > 0);
        let chain_key = is_v4
            .then(|| {
                chain_key_for_generation(
                    &request_hash,
                    scope.as_ref(),
                    generation,
                    activation_ranked_at,
                )
            })
            .or_else(|| is_v3.then(|| chain_key_for_scope(&request_hash, scope.as_ref(), epoch)))
            .transpose()?;
        Ok(Self {
            request_hash,
            chain_key,
            format_version: is_v4
                .then_some(GENERATION_CHAIN_FORMAT_VERSION)
                .or_else(|| is_v3.then_some(SCOPED_CHAIN_FORMAT_VERSION)),
            rank_state_epoch: (is_v3 || is_v4).then_some(epoch),
            memory_scope: scope,
            ranked_at: activation_ranked_at,
            ranker,
        })
    }

    fn storage_key(&self) -> &str {
        self.chain_key
            .as_ref()
            .unwrap_or(&self.request_hash)
            .as_str()
    }
}

/// Hard cap on candidates fetched per retrieval route.
///
/// A one-character query matched 108,990 documents and materialized every one
/// into memory before truncating. Retrieval only needs enough candidates to fill
/// a page after fusion, so each route is bounded.
const MAX_ROUTE_CANDIDATES: u32 = 2_000;
/// How many distinct search chains stay cached. Older ones are evicted.
const SEARCH_CHAIN_RETENTION: i64 = 64;
const MAX_VECTOR_CANDIDATES: usize = 400;
/// Graph expansion bound per hop. A hub node can otherwise pull in a large fraction of
/// the graph and make latency and result size depend on the corpus shape.
const MAX_GRAPH_CANDIDATES: u32 = 2_000;
/// Above this many unapplied outbox events, a full rebuild is cheaper and self-cleaning.
const REBUILD_PENDING_THRESHOLD: u64 = 5_000;

#[derive(Debug, Default)]
struct QueryPlan {
    fts_terms: Vec<String>,
    like_terms: Vec<String>,
}

#[derive(Debug)]
struct FusionBuilder {
    revision_id: RevisionId,
    score: f64,
    direct_relevance: f64,
    match_routes: BTreeSet<String>,
    occurrence_ids: Vec<String>,
}

pub struct SearchService<'a> {
    store: &'a mut Store,
    /// Optional provider for the query embedding. Without one the semantic
    /// channel is skipped and search runs lexical-only.
    embedder: Option<&'a dyn crate::model::Embedder>,
    memory_scope: Option<MemoryScope>,
}

/// Owns only the read transaction that it starts. A caller-managed transaction is
/// reused and left open; every owned early return rolls back through Drop.
struct FreshReadSnapshot<'a> {
    connection: &'a Connection,
    owned: bool,
}

struct FreshIndexState {
    index_commit: u64,
    generation: u64,
}

impl<'a> FreshReadSnapshot<'a> {
    fn begin(connection: &'a Connection) -> Result<Self> {
        let owned = connection.is_autocommit();
        if owned {
            connection.execute_batch("BEGIN DEFERRED")?;
        }
        Ok(Self { connection, owned })
    }
}

impl Drop for FreshReadSnapshot<'_> {
    fn drop(&mut self) {
        if self.owned {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

impl<'a> SearchService<'a> {
    pub fn new(store: &'a mut Store) -> Self {
        Self {
            store,
            embedder: None,
            memory_scope: None,
        }
    }

    /// Attach the configured embedding provider.
    pub fn with_embedder(mut self, embedder: &'a dyn crate::model::Embedder) -> Self {
        self.embedder = Some(embedder);
        self
    }

    /// Bind request identity and recall gates to one normalized memory scope.
    pub fn with_memory_scope(mut self, scope: MemoryScope) -> Result<Self> {
        self.memory_scope = Some(MemoryScope::new(scope.scope_type, &scope.scope_id)?);
        Ok(self)
    }
}

impl std::fmt::Debug for SearchService<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SearchService")
            .field("has_embedder", &self.embedder.is_some())
            .field("has_memory_scope", &self.memory_scope.is_some())
            .finish()
    }
}

impl<'a> SearchService<'a> {
    /// Error marker: the index needs a writer-side rebuild before computing.
    pub const NEEDS_INDEX_REBUILD: &'static str = "gswiki: index rebuild required";

    /// One-shot writer path (CLI, MCP, single-process): replay pending events,
    /// compute in-process, then persist the audit. HTTP uses the split path
    /// (reader compute + writer audit) so a slow query never blocks other readers.
    pub fn search(&mut self, query: QuerySpec) -> Result<SearchOutcome> {
        if query.cursor.is_none() {
            // Preserve the long-standing freshness contract: every search first
            // drains the outbox (cheap incremental replay, never a full rebuild
            // unless the backlog or version demands it).
            let worker = crate::outbox::OutboxWorker::new(&*self.store);
            if worker.health()?.pending <= REBUILD_PENDING_THRESHOLD {
                let replay = worker.process_pending()?;
                if replay.failed > 0 {
                    return Err(EngineError::InvalidState(format!(
                        "search index replay failed for {} event(s)",
                        replay.failed
                    )));
                }
            }
        }
        match self.search_compute(query.clone()) {
            Ok((outcome, payload)) => {
                Self::persist_audit(self.store, payload)?;
                Ok(outcome)
            }
            Err(EngineError::InvalidState(message)) if message == Self::NEEDS_INDEX_REBUILD => {
                self.rebuild_index()?;
                let (outcome, payload) = self.search_compute(query)?;
                Self::persist_audit(self.store, payload)?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    /// Read-only index freshness check. `None` means a writer rebuild is needed.
    pub fn check_index_current(&self) -> Result<Option<(u64, u64)>> {
        let current_commit = self.current_commit()?;
        let version_current: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT value FROM canonical_search_meta WHERE key='index_version'",
                [],
                |row| row.get(0),
            )
            .ok();
        if version_current.as_deref() == Some(INDEX_VERSION) {
            if let Some(index_commit) = self.indexed_commit()? {
                let pending = crate::outbox::OutboxWorker::new(&*self.store)
                    .health()?
                    .pending;
                if pending <= REBUILD_PENDING_THRESHOLD {
                    return Ok(Some((current_commit, index_commit)));
                }
            }
        }
        Ok(None)
    }

    /// Compute the full query result without any SQLite writes (artifact files
    /// excepted: they are content-addressed and lock-free). Returns the outcome
    /// plus everything `persist_audit` must write. Used by HTTP on a reader
    /// connection so concurrent searches share the WAL readers instead of
    /// queueing behind one writer mutex.
    pub fn search_compute(&mut self, query: QuerySpec) -> Result<(SearchOutcome, SearchAudit)> {
        query.validate().map_err(EngineError::InvalidData)?;
        if query.max_depth > 3 {
            return Err(EngineError::InvalidData(
                "max_depth > 3 is not supported in the current graph expansion".into(),
            ));
        }
        if query.detail != OutputDetail::default() {
            return Err(EngineError::InvalidData(
                "non-default detail levels are not implemented in lexical search".into(),
            ));
        }
        let envelope = OperationEnvelope::new("canonical.search");
        let mut audit = AuditManifest::new(envelope.operation_id.clone(), SnapshotId::new());
        audit
            .transition(AuditStatus::Executing)
            .map_err(EngineError::InvalidState)?;
        let ranker = Ranker::from_env();
        // The embedder identity is part of the cache key: two models with the same name and
        // different dimensions produce incomparable vectors, and a cached chain would hide
        // that the semantic channel changed shape.
        let embedder_identity = self
            .embedder
            .map(|embedder| format!("{}:{}", embedder.model(), embedder.dim()));
        let static_query_hash = query_hash(&query, ranker, embedder_identity.as_deref())?;
        let request_scope = self
            .memory_scope
            .clone()
            .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
            .transpose()?;
        let request_hash = request_hash_for_scope(&static_query_hash, request_scope.as_ref())?;
        let mut query_hash = request_hash.clone();
        let artifacts = self.store.artifact_store()?;
        let mut _fresh_read = None;
        let historical_chain = match (&query.cursor, &query.snapshot) {
            (None, SnapshotSelector::At(snapshot_id)) => {
                self.find_latest_chain_for_request(snapshot_id, &request_hash, &request_scope)?
            }
            _ => None,
        };

        let (chain, cache, offset) = if let Some(encoded) = &query.cursor {
            let cursor = decode_cursor(encoded)?;
            validate_cursor_request_identity(&cursor, &query, &request_hash, &request_scope)?;
            let chain = match &cursor.decision_id {
                Some(_) => self.load_decision_chain(&cursor)?,
                None => self.load_chain(&cursor.snapshot_id, &request_hash)?,
            };
            (chain, "snapshot_chain".into(), cursor.offset)
        } else if let Some(chain) = historical_chain {
            // SnapshotSelector::At has no generation field. A retained chain is the
            // historical API's generation evidence, so do not replace it with current G.
            (chain, "snapshot_chain".into(), 0)
        } else {
            let Some((current_commit, index_commit)) = self.check_index_current()? else {
                return Err(EngineError::InvalidState(Self::NEEDS_INDEX_REBUILD.into()));
            };
            let snapshot_id = match &query.snapshot {
                SnapshotSelector::Latest => {
                    match self.snapshot_for_commit(current_commit, index_commit) {
                        Ok(id) => id,
                        // Snapshot minting is a write. On a read-only connection it
                        // fails with SQLITE_READONLY; route that to the writer path
                        // instead of erroring the query. After a publish the first
                        // search therefore runs on the writer (mints the snapshot),
                        // and every later search shares the WAL readers.
                        Err(error) if is_readonly_error(&error) => {
                            return Err(EngineError::InvalidState(
                                Self::NEEDS_INDEX_REBUILD.into(),
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }
                SnapshotSelector::At(id) => id.clone(),
            };
            _fresh_read = Some(FreshReadSnapshot::begin(self.store.connection())?);
            let snapshot_commit = self.current_commit()?;
            let Some(snapshot_index_commit) = self.indexed_commit()? else {
                return Err(EngineError::InvalidState(Self::NEEDS_INDEX_REBUILD.into()));
            };
            if snapshot_commit != current_commit || snapshot_index_commit != index_commit {
                return Err(EngineError::InvalidState(Self::NEEDS_INDEX_REBUILD.into()));
            }
            let generation = crate::retrieval::retrieval_generation(self.store.connection())?;
            let index_state = FreshIndexState {
                index_commit,
                generation,
            };
            let identity = ChainIdentity::new(
                static_query_hash,
                request_scope,
                crate::memory_event::rank_state_epoch(self.store)?,
                generation,
                ranker,
                (ranker == Ranker::Activation).then(Utc::now),
            )?;
            query_hash = identity.request_hash.clone();
            let expected_format = (identity.format_version
                == Some(GENERATION_CHAIN_FORMAT_VERSION))
            .then_some(ChainFormat::V4);
            let cached =
                match self.find_chain(&snapshot_id, identity.storage_key(), expected_format)? {
                    Some(chain) if self.chain_is_active(&chain)? => Some(chain),
                    _ => None,
                };
            if let Some(chain) = cached {
                (chain, "snapshot_chain".into(), 0)
            } else {
                let (snapshot_commit, snapshot_index_commit) =
                    self.snapshot_commits(&snapshot_id)?;
                if snapshot_commit != current_commit || snapshot_index_commit != index_commit {
                    return Err(EngineError::NotFound(
                        "historical snapshot has no retained results for this query".into(),
                    ));
                }
                let chain = self.generate_chain(
                    &artifacts,
                    &envelope.operation_id,
                    &snapshot_id,
                    &identity,
                    &query,
                    &index_state,
                )?;
                (chain, "new_index".into(), 0)
                // Note: chain persistence is deferred to `persist_audit`.
            }
        };
        audit.snapshot_id = chain.snapshot_id.clone();
        let (slice, evidence) =
            paginate(self.store, &chain, &query, &envelope.operation_id, offset)?;
        let mut attachments: Vec<(&'static str, ArtifactRef)> = vec![
            ("candidate_root", chain.candidate_root.clone()),
            ("fusion_root", chain.fusion_root.clone()),
        ];
        audit.candidate_root = Some(chain.candidate_root.clone());
        audit.coverage.candidates = CoverageStatus::Complete;

        let execution = ExecutionRecord {
            operation_id: envelope.operation_id.clone(),
            provider: "canonical-search".into(),
            model: "none".into(),
            capture_mode: CaptureMode::ObservableOnly,
            events: vec![
                ExecutionEvent {
                    sequence: 0,
                    kind: InteractionKind::ToolCall,
                    observed_at: Utc::now(),
                    payload: serde_json::to_value(&query)?,
                },
                ExecutionEvent {
                    sequence: 1,
                    kind: InteractionKind::ToolResult,
                    observed_at: Utc::now(),
                    payload: serde_json::to_value(&slice)?,
                },
            ],
        };
        let execution_root = execution.put(&artifacts)?;
        attachments.push(("execution_root", execution_root.clone()));
        audit.reasoning_root = Some(execution_root);
        audit.coverage.observable_execution = CoverageStatus::Complete;

        let trace = TraceSummary {
            trace_id: TraceId::new(),
            operation_id: envelope.operation_id.clone(),
            snapshot_id: chain.snapshot_id.clone(),
            status: "completed".into(),
            stages: vec![
                stage("normalize", 0, 1, 1, 0, None),
                stage(
                    "lexical_candidates",
                    1,
                    chain.indexed_documents,
                    chain.candidate_records,
                    0,
                    Some(chain.candidate_root.hash.to_string()),
                ),
                stage(
                    "fusion",
                    2,
                    chain.candidate_records,
                    chain.fused.len() as u64,
                    0,
                    Some(chain.fusion_root.hash.to_string()),
                ),
                stage(
                    "assemble",
                    3,
                    chain.fused.len() as u64,
                    slice.items.len() as u64,
                    slice.coverage.omitted,
                    None,
                ),
            ],
        };
        let trace_ref = put_json(&artifacts, &trace, "application/vnd.gswiki.trace+json")?;
        attachments.push(("trace", trace_ref));
        let outbox = crate::outbox::OutboxWorker::new(&*self.store).health()?;
        let payload = SearchAudit {
            manifest: audit.clone(),
            chain: chain.clone(),
            cache_chain: cache == "new_index" && !chain.degraded,
            attachments,
            run: (
                query.clone(),
                query_hash.clone(),
                slice.clone(),
                trace.clone(),
            ),
        };
        Ok((
            SearchOutcome {
                operation_id: envelope.operation_id,
                decision_id: Some(decision_id_for_chain(&chain)?),
                rank_state_epoch: Some(chain_epoch(&chain)),
                memory_scope: chain.memory_scope.clone(),
                snapshot_id: chain.snapshot_id,
                slice,
                evidence,
                candidate_root: chain.candidate_root,
                fusion_root: chain.fusion_root,
                trace,
                audit_status: audit.status,
                cache,
                staleness: Staleness {
                    canonical_commit: outbox.canonical_commit,
                    index_commit: outbox.watermark,
                    pending_events: outbox.pending,
                    dead_events: outbox.dead,
                },
            },
            payload,
        ))
    }

    /// Persist everything `search_compute` deliberately did not write. Runs on
    /// the single writer for a few milliseconds of INSERTs, never for the
    /// seconds a cold query spends embedding and scanning.
    pub fn persist_audit(store: &Store, payload: SearchAudit) -> Result<()> {
        let connection = store.connection();
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        let outcome = (|| {
            store.save_manifest(&payload.manifest)?;
            for (label, reference) in &payload.attachments {
                store.attach_artifact(&payload.manifest.operation_id, label, reference)?;
            }
            let decision_id = decision_id_for_chain(&payload.chain)?;
            let storage_key = chain_storage_key(&payload.chain)?;
            connection.execute(
                "INSERT OR IGNORE INTO canonical_recall_decision(
                    decision_id,snapshot_id,query_hash,original_operation_id,
                    fusion_root_json,chain_json,created_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    decision_id.as_str(),
                    payload.chain.snapshot_id.as_str(),
                    storage_key,
                    payload.chain.original_operation_id.as_str(),
                    serde_json::to_string(&payload.chain.fusion_root)?,
                    serde_json::to_string(&payload.chain)?,
                    Utc::now().to_rfc3339()
                ],
            )?;
            let persisted = load_decision_record_on_connection(connection, &decision_id)?;
            if persisted.snapshot_id != payload.chain.snapshot_id
                || persisted.query_hash != storage_key
                || persisted.fusion_root.hash != payload.chain.fusion_root.hash
            {
                return Err(decision_conflict());
            }
            if payload.cache_chain {
                let chain = &payload.chain;
                let storage_key = chain_storage_key(chain)?;
                // Best-effort cache persistence: losing it only costs cursor reuse.
                let _ = connection.execute(
                    "INSERT OR IGNORE INTO canonical_search_chain(
                        snapshot_id,query_hash,original_operation_id,chain_json,created_at
                     ) VALUES (?1,?2,?3,?4,?5)",
                    params![
                        chain.snapshot_id.as_str(),
                        storage_key,
                        chain.original_operation_id.as_str(),
                        serde_json::to_string(chain)?,
                        Utc::now().to_rfc3339()
                    ],
                );
                let _ = connection.execute(
                    "DELETE FROM canonical_search_chain WHERE rowid NOT IN (
                        SELECT rowid FROM canonical_search_chain
                        ORDER BY created_at DESC LIMIT ?1
                     )",
                    [SEARCH_CHAIN_RETENTION],
                );
            }
            let (query, query_hash, slice, trace) = &payload.run;
            Self::persist_run_static(store, query, query_hash, &payload.chain, slice, trace)?;
            Ok(())
        })();
        match outcome {
            Ok(()) => match connection.execute_batch("COMMIT;") {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK;");
                    Err(error.into())
                }
            },
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK;");
                Err(error)
            }
        }
    }

    fn persist_run_static(
        store: &Store,
        query: &QuerySpec,
        query_hash: &ContentHash,
        chain: &SearchChain,
        slice: &KnowledgeSlice,
        trace: &TraceSummary,
    ) -> Result<()> {
        if query_hash.as_str() != chain.query_hash {
            return Err(decision_conflict());
        }
        let storage_key = chain_storage_key(chain)?;
        store.connection().execute(
            "INSERT INTO canonical_search_run(
                operation_id,snapshot_id,query_hash,query_json,slice_json,trace_json,created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                trace.operation_id.as_str(),
                slice.snapshot_id.as_str(),
                storage_key,
                serde_json::to_string(query)?,
                serde_json::to_string(slice)?,
                serde_json::to_string(trace)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// Build or refresh the keyword index without performing a query.
    /// Deliberately excludes embeddings: those need a network round trip per
    /// batch and must never block server startup or the first search.
    pub fn ensure_index(&mut self) -> Result<u64> {
        let (commit, _) = self.rebuild_index()?;
        Ok(commit)
    }

    /// Refresh vector embeddings for changed documents. Slow and network-bound,
    /// so callers run it separately from the keyword index build.
    pub fn refresh_vectors(&self) -> Result<u64> {
        crate::vector::VectorIndex::new(self.store).rebuild_units()
    }

    /// Coverage of the object-level vector index.
    pub fn vector_coverage(&self) -> Result<serde_json::Value> {
        crate::vector::VectorIndex::new(self.store).coverage()
    }

    /// Embed a bounded slice of pending objects. Returns how many were embedded
    /// and how many remain, so a caller can loop without holding one request open.
    pub fn backfill_vectors(
        &self,
        embedder: &dyn crate::model::Embedder,
        limit: usize,
    ) -> Result<crate::vector::BackfillProgress> {
        crate::vector::VectorIndex::new(self.store).backfill(embedder, limit)
    }

    /// Refresh using an explicit provider.
    pub fn refresh_vectors_with(&self, embedder: &dyn crate::model::Embedder) -> Result<u64> {
        crate::vector::VectorIndex::new(self.store).refresh_with(embedder)
    }

    pub fn rebuild_index(&mut self) -> Result<(u64, u64)> {
        let current_commit = self.current_commit()?;
        let version_current: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT value FROM canonical_search_meta WHERE key='index_version'",
                [],
                |row| row.get(0),
            )
            .ok();
        // Derived state is maintained by the outbox, not by rebuilding on commit drift.
        // A publish used to make the next search re-insert all 126k rows; now the worker
        // catches up incrementally and a failure leaves a measurable lag instead of a
        // silently repeated full rebuild.
        //
        // There is one exception: a very large backlog (an imported corpus that was never
        // drained, or a service that was down for a long time) is cheaper to rebuild than
        // to replay event by event, and a rebuild is the only path that also clears the
        // backlog's "unapplied" bookkeeping. The threshold is deliberately conservative.
        if version_current.as_deref() == Some(INDEX_VERSION) && self.indexed_commit()?.is_some() {
            let pending = crate::outbox::OutboxWorker::new(&*self.store)
                .health()?
                .pending;
            if pending <= REBUILD_PENDING_THRESHOLD {
                let replay = crate::outbox::OutboxWorker::new(&*self.store).process_pending()?;
                if replay.failed > 0 {
                    return Err(EngineError::InvalidState(format!(
                        "search index replay failed for {} event(s)",
                        replay.failed
                    )));
                }
                let index_commit = self.indexed_commit()?.unwrap_or(0);
                return Ok((current_commit, index_commit));
            }
            eprintln!(
                "search index: {pending} unapplied events exceed the replay threshold;                  rebuilding from canonical instead"
            );
        }
        let transaction = self.store.connection_mut().transaction()?;
        let current_commit = transaction.query_row(
            "SELECT COALESCE(MAX(commit_seq),0) FROM canonical_commit",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64;
        let raw_documents = {
            let mut statement = transaction.prepare(
                "SELECT ko.knowledge_id,kr.revision_id,ko.kind,kr.payload_json
                 FROM knowledge_object ko
                 JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
                 WHERE ko.state = 'active'",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        // Reading-projection context: a knowledge object that belongs to a
        // document section has clean, reconstructed prose. Using it as the
        // excerpt source beats the raw chunk text, which carries markdown noise.
        let section_context = load_section_context(&transaction)?;
        // Concepts hang off a heading, not off a section row, so their summary has
        // to come from the section that carries the same heading.
        let heading_context = load_heading_context(&transaction)?;
        let mut documents = Vec::new();
        for (id, revision, kind, payload) in raw_documents {
            let knowledge_id = KnowledgeId::from_value(id).map_err(EngineError::InvalidData)?;
            let context = section_context.get(knowledge_id.as_str());
            documents.push(document_from_payload(
                knowledge_id,
                RevisionId::from_value(revision).map_err(EngineError::InvalidData)?,
                kind,
                serde_json::from_str(&payload)?,
                context,
                &heading_context,
            )?);
        }
        transaction.execute("DELETE FROM canonical_search_fts", [])?;
        transaction.execute("DELETE FROM canonical_search_document", [])?;
        for document in &documents {
            transaction.execute(
                "INSERT INTO canonical_search_document(
                    knowledge_id,revision_id,kind,title,summary,search_text,commit_seq
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    document.knowledge_id.as_str(),
                    document.revision_id.as_str(),
                    document.kind,
                    document.title,
                    document.summary,
                    document.search_text,
                    current_commit as i64
                ],
            )?;
            transaction.execute(
                "INSERT INTO canonical_search_fts(content,knowledge_id,revision_id) VALUES (?1,?2,?3)",
                params![document.search_text, document.knowledge_id.as_str(), document.revision_id.as_str()],
            )?;
        }
        transaction.execute(
            "INSERT INTO canonical_search_meta(key,value) VALUES ('index_commit',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [current_commit.to_string()],
        )?;
        transaction.execute(
            "INSERT INTO canonical_search_meta(key,value) VALUES ('index_version',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [INDEX_VERSION],
        )?;
        // The rebuild already read Canonical directly. Its content, backlog markers,
        // watermark/index_commit and G become visible in one SQLite commit or not at all.
        crate::outbox::OutboxWorker::mark_all_applied_on_connection(&transaction)?;
        crate::retrieval::advance_retrieval_generation(&transaction)?;
        transaction.commit()?;
        Ok((
            current_commit,
            self.indexed_commit()?.unwrap_or(current_commit),
        ))
    }

    /// Run one FTS expression; returns ranked matches or an error to fall back on.
    fn fts_candidates(store: &Store, expression: &str) -> Result<Vec<(String, String, f64)>> {
        let mut statement = store.connection().prepare(
            "SELECT knowledge_id,revision_id,bm25(canonical_search_fts) AS rank
             FROM canonical_search_fts WHERE canonical_search_fts MATCH ?1
             ORDER BY rank,knowledge_id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![expression, MAX_ROUTE_CANDIDATES], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    fn generate_chain(
        &self,
        artifacts: &ArtifactStore,
        operation_id: &OperationId,
        snapshot_id: &SnapshotId,
        identity: &ChainIdentity,
        query: &QuerySpec,
        index_state: &FreshIndexState,
    ) -> Result<SearchChain> {
        let __t0 = std::time::Instant::now();
        let plan = plan_query(&query.text);
        let documents = self.current_documents(index_state.index_commit, index_state.generation)?;
        let __t_docs = __t0.elapsed();
        let (mut batch, degraded) =
            self.candidate_batch(operation_id, snapshot_id, &plan, &query.text)?;
        let __t_batch = __t0.elapsed();
        self.filter_retired_records(&mut batch)?;
        if query.max_depth > 0 && !batch.records.is_empty() {
            self.graph_expand(&mut batch, query.max_depth, &query.relation_allowlist)?;
        }
        let candidate_records = batch.records.len() as u64;
        let fused = apply_dimensions(
            self.store,
            fuse(batch.records.clone()),
            query,
            identity.ranker,
            identity.ranked_at,
        )?;
        let (fused, decision_recall_statuses) = self.filter_retired_fused(fused)?;
        let __t_fuse = __t0.elapsed();
        if std::env::var_os("GSWIKI_PROFILE").is_some() {
            eprintln!(
                "profile: docs={}ms batch=+{}ms fuse=+{}ms",
                __t_docs.as_millis(),
                (__t_batch - __t_docs).as_millis(),
                (__t_fuse - __t_batch).as_millis()
            );
        }
        let chunk = batch.put(artifacts)?;
        let candidate_manifest = CandidateArtifactManifest {
            operation_id: operation_id.clone(),
            chunks: vec![chunk],
            total_records: candidate_records,
        };
        let candidate_root = put_json(
            artifacts,
            &candidate_manifest,
            "application/vnd.gswiki.candidate-manifest+json",
        )?;
        let fusion_root = put_json(
            artifacts,
            &fused,
            "application/vnd.gswiki.fused-candidates+json",
        )?;
        // The chain used to persist every scored candidate document, which for a
        // one-character query meant 108,990 rows and a 65 MB JSON blob per search.
        // Assembly only reads documents reachable from the fused list, so keep
        // exactly those.
        let referenced: std::collections::BTreeSet<&KnowledgeId> = fused
            .iter()
            .map(|candidate| &candidate.knowledge_id)
            .collect();
        let kept_documents: Vec<SearchDocument> = documents
            .values()
            .filter(|document| referenced.contains(&document.knowledge_id))
            .cloned()
            .map(|document| SearchDocument {
                // Assembly renders title/summary/kind only; dropping the source
                // text keeps a cached chain small.
                search_text: String::new(),
                ..document
            })
            .collect();
        let chain = SearchChain {
            snapshot_id: snapshot_id.clone(),
            query_hash: identity.request_hash.to_string(),
            chain_key: identity.chain_key.as_ref().map(ToString::to_string),
            format_version: identity.format_version,
            rank_state_epoch: identity.rank_state_epoch,
            memory_scope: identity.memory_scope.clone(),
            ranked_at: identity.ranked_at,
            degraded,
            decision_recall_statuses,
            original_operation_id: operation_id.clone(),
            candidate_root,
            fusion_root,
            indexed_documents: kept_documents.len() as u64,
            documents: kept_documents,
            fused,
            candidate_records,
        };
        // Chain persistence moved to `persist_audit`: compute stays read-only so
        // HTTP can run it on a WAL reader. Returning the in-memory chain is always
        // correct; persistence is only a cursor-reuse optimisation.
        Ok(chain)
    }

    fn candidate_batch(
        &self,
        operation_id: &OperationId,
        snapshot_id: &SnapshotId,
        plan: &QueryPlan,
        query_text: &str,
    ) -> Result<(CandidateBatch, bool)> {
        let __bt = std::time::Instant::now();
        let mut records = Vec::new();
        let mut degraded = false;
        // 精确匹配优先：原始查询整体与 concept 的 name/alias 完全匹配时，
        // 作为强候选（0.95）——别名精确匹配是强信号，不应被高频词的
        // BM25 淹没（R84 实测别名查询 recall@5 仅 50% 的根因）。
        for (rank, (id, revision)) in self
            .exact_name_alias_candidates(query_text)?
            .into_iter()
            .enumerate()
        {
            records.push(candidate_record(
                format!("exact:{id}"),
                &id,
                &revision,
                "exact",
                0.95,
                rank,
            )?);
        }
        if !plan.fts_terms.is_empty() {
            // Require every term first (AND). OR-joining let a two-word query
            // match any document containing either word: `Rust async` returned
            // 1129 candidates, which buries the real hits in the top page.
            let quoted: Vec<String> = plan
                .fts_terms
                .iter()
                .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
                .collect();
            // Relaxation ladder: precise phrase first, then any-term, then a
            // trigram expansion. A whole Chinese sentence often appears in no
            // document verbatim, so the last rung is what lets long CJK queries
            // return anything at all.
            let ladder: Vec<String> = std::iter::once(quoted.join(" AND "))
                .chain(std::iter::once(quoted.join(" OR ")))
                .chain(cjk_trigram_expression(query_text))
                .collect();
            for expression in ladder {
                let rows = match Self::fts_candidates(self.store, &expression) {
                    Ok(rows) => rows,
                    Err(_) => continue,
                };
                if rows.is_empty() {
                    continue;
                }
                for (rank, (id, revision, bm25)) in rows.into_iter().enumerate() {
                    records.push(candidate_record(
                        format!("fts:{id}"),
                        &id,
                        &revision,
                        "fts5",
                        normalize_bm25(bm25),
                        rank,
                    )?);
                }
                break;
            }
        }
        let __t_fts = __bt.elapsed();
        // LIKE is a substring fallback. Running it unconditionally let long
        // documents accumulate extra route hits and outrank precise titles.
        let run_like = records.len() < MAX_ROUTE_CANDIDATES as usize / 4;
        for (term_index, term) in plan.like_terms.iter().enumerate().filter(|_| run_like) {
            let pattern = format!("%{}%", escape_like(term));
            // 标题命中是强精确信号，给 0.75；正文命中给 0.45，压过向量通道的
            // 0.42 准入线——否则「熔断」这类双字 CJK 词（trigram 索引不可见，
            // 只能走这条路）的真匹配会被语义噪声整页埋没。
            let mut statement = self.store.connection().prepare(
                "SELECT knowledge_id,revision_id,(title LIKE ?1 ESCAPE '\\') AS in_title
                 FROM canonical_search_document
                 WHERE search_text LIKE ?1 ESCAPE '\\'
                 ORDER BY in_title DESC, knowledge_id LIMIT ?2",
            )?;
            let rows = statement.query_map(params![pattern, MAX_ROUTE_CANDIDATES], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for (rank, row) in rows.enumerate() {
                let (id, revision, in_title) = row?;
                let score = if in_title != 0 { 0.75 } else { 0.45 };
                records.push(candidate_record(
                    format!("like:{term_index}:{id}"),
                    &id,
                    &revision,
                    "like",
                    score,
                    rank,
                )?);
            }
        }
        // Semantic recall always contributes. Firing it only when lexical search
        // returned nothing made the channel effectively dead: a query with any
        // trigram match skipped vectors entirely, so paraphrases never surfaced.
        //
        // It runs only when a provider is configured AND the stored vectors were
        // produced by that same model. Mixing models yields meaningless cosine
        // similarity, so a configuration change disables the channel until the
        // index is rebuilt rather than silently returning worse results.
        const VECTOR_MIN_SCORE: f64 = 0.42;
        let __t_like = __bt.elapsed();
        let semantic_ready = match self.embedder {
            Some(embedder) => {
                crate::vector::state(
                    self.store,
                    Some((embedder.model().to_owned(), embedder.dim())),
                )?
                .usable
            }
            None => false,
        };
        if semantic_ready {
            if let Some(embedder) = self.embedder {
                match embedder.embed_one(query_text) {
                    Ok(query_vector) => {
                        let vector_index = crate::vector::VectorIndex::new(self.store);
                        match vector_index.search_for_provider(
                            &query_vector,
                            MAX_VECTOR_CANDIDATES,
                            embedder.model(),
                            embedder.dim(),
                        ) {
                            Ok(vector_candidates) => {
                                for (rank, candidate) in vector_candidates.into_iter().enumerate() {
                                    if candidate.score < VECTOR_MIN_SCORE {
                                        continue;
                                    }
                                    records.push(CandidateRecord {
                                        occurrence_id: format!("vector:{}", candidate.knowledge_id),
                                        knowledge_id: candidate.knowledge_id,
                                        revision_id: Some(candidate.revision_id),
                                        route: "vector".into(),
                                        score_bits: candidate.score.to_bits(),
                                        rank: rank as u32,
                                        status: CandidateStatus::Emitted,
                                        reason: None,
                                        parent_occurrence_id: None,
                                    });
                                }
                            }
                            Err(_) => degraded = true,
                        }
                    }
                    Err(_) => degraded = true,
                }
            }
        }
        records.sort_by(|a, b| {
            a.route
                .cmp(&b.route)
                .then(a.rank.cmp(&b.rank))
                .then(a.knowledge_id.cmp(&b.knowledge_id))
        });
        if std::env::var_os("GSWIKI_PROFILE").is_some() {
            eprintln!(
                "profile batch: fts={}ms like=+{}ms vector=+{}ms",
                __t_fts.as_millis(),
                (__t_like - __t_fts).as_millis(),
                (__bt.elapsed() - __t_like).as_millis()
            );
        }
        Ok((
            CandidateBatch {
                operation_id: operation_id.clone(),
                stage: "lexical_candidates".into(),
                index_revision: snapshot_id.to_string(),
                records,
            },
            degraded,
        ))
    }

    fn current_documents(
        &self,
        index_commit: u64,
        generation: u64,
    ) -> Result<std::sync::Arc<BTreeMap<KnowledgeId, SearchDocument>>> {
        // 全量文档加载在 13.6 万对象时要 ~630ms（R69 profiling 实测），
        // 是冷查询的绝对大头。进程级缓存以「库路径+index_commit+G」为 key：
        // 同 commit 的重投影与 writer 推进 G 后也不复用旧文档。
        let key = format!(
            "{}:{}:{}",
            self.store.root().display(),
            index_commit,
            generation
        );
        let cache = documents_cache();
        if let Some(hit) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            return Ok(std::sync::Arc::clone(hit));
        }
        let mut statement = self.store.connection().prepare(
            "SELECT knowledge_id,revision_id,kind,title,summary,search_text
             FROM canonical_search_document ORDER BY knowledge_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut documents = BTreeMap::new();
        for row in rows {
            let (id, revision, kind, title, summary, search_text) = row?;
            let document = SearchDocument {
                knowledge_id: KnowledgeId::from_value(&id).map_err(EngineError::InvalidData)?,
                revision_id: RevisionId::from_value(revision).map_err(EngineError::InvalidData)?,
                kind,
                title,
                summary,
                search_text,
            };
            documents.insert(document.knowledge_id.clone(), document);
        }
        let documents = std::sync::Arc::new(documents);
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        // 同一库只保留最新 commit 的缓存，避免无限增长。
        let prefix = format!("{}:", self.store.root().display());
        guard.retain(|k, _| !k.starts_with(&prefix));
        guard.insert(key, std::sync::Arc::clone(&documents));
        Ok(documents)
    }

    /// BFS expand through relation_participant: knowledge → assertion → other knowledge.
    /// Seed candidates from lexical search are starting nodes; neighbors become "graph" route candidates.
    fn graph_expand(
        &self,
        batch: &mut CandidateBatch,
        max_depth: u16,
        allowlist: &[String],
    ) -> Result<()> {
        self.graph_expand_with_limit(batch, max_depth, allowlist, MAX_GRAPH_CANDIDATES)
    }

    fn graph_expand_with_limit(
        &self,
        batch: &mut CandidateBatch,
        max_depth: u16,
        allowlist: &[String],
        max_candidates: u32,
    ) -> Result<()> {
        let seed_ids: Vec<String> = batch
            .records
            .iter()
            .filter(|r| r.status == CandidateStatus::Emitted)
            .map(|r| r.knowledge_id.as_str().to_owned())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        if seed_ids.is_empty() {
            return Ok(());
        }
        let mut visited: HashSet<String> = seed_ids.iter().cloned().collect();
        let mut frontier: Vec<String> = seed_ids;
        let mut graph_records = Vec::new();
        for depth in 1..=max_depth {
            if frontier.is_empty() {
                break;
            }
            let placeholders = frontier.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            // Traversal must distinguish semantic relations from structural
            // adjacency. Expanding through 94k CO_OCCURS edges turns a focused
            // query into "everything in the same document".
            let mut sql = format!(
                "SELECT DISTINCT rp2.target_id, target_obj.head_revision
                 FROM relation_participant rp1
                 JOIN relation_participant rp2 ON rp2.revision_id = rp1.revision_id
                 JOIN knowledge_object relation_obj ON relation_obj.head_revision = rp1.revision_id
                 LEFT JOIN canonical_signal relation_signal ON relation_signal.knowledge_id = relation_obj.knowledge_id
                 JOIN knowledge_object target_obj ON target_obj.knowledge_id = rp2.target_id
                   AND target_obj.state = 'active'
                 WHERE rp1.target_id IN ({placeholders})
                   AND rp2.target_id IS NOT NULL
                   AND rp2.target_id != rp1.target_id"
            );
            if allowlist.is_empty() {
                // Default: only relations that assert something about the pair.
                sql.push_str(
                    " AND COALESCE(relation_signal.relation_class, 'semantic') = 'semantic'",
                );
            } else {
                // Explicit predicates override the default class filter.
                let allowed = allowlist
                    .iter()
                    .map(|predicate| format!("'{}'", predicate.replace('\'', "''")))
                    .collect::<Vec<_>>()
                    .join(",");
                sql.push_str(&format!(
                    " AND json_extract((SELECT payload_json FROM knowledge_revision WHERE revision_id = rp1.revision_id), '$.value.relation.predicate_id') IN ({allowed})"
                ));
            }
            if self.memory_scope.is_some() {
                // Missing rows are neutral. Retired targets and retired relation
                // objects are removed in SQL, before the bounded LIMIT is applied.
                sql.push_str(
                    " AND NOT EXISTS (
                        SELECT 1 FROM canonical_memory_access_state target_memory
                        WHERE target_memory.knowledge_id=target_obj.knowledge_id
                          AND target_memory.scope_type=? AND target_memory.scope_id=?
                          AND target_memory.recall_status='retired')
                      AND NOT EXISTS (
                        SELECT 1 FROM canonical_memory_access_state relation_memory
                        WHERE relation_memory.knowledge_id=relation_obj.knowledge_id
                          AND relation_memory.scope_type=? AND relation_memory.scope_id=?
                          AND relation_memory.recall_status='retired')",
                );
            }
            // Every retrieval route needs a bound; this one had none, so a hub node could
            // expand into an unbounded frontier.
            sql.push_str(&format!(" ORDER BY rp2.target_id LIMIT {max_candidates}"));
            let mut statement = self.store.connection().prepare(&sql)?;
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = frontier
                .iter()
                .cloned()
                .map(|id| Box::new(id) as Box<dyn rusqlite::ToSql>)
                .collect();
            if let Some(scope) = &self.memory_scope {
                for _ in 0..2 {
                    values.push(Box::new(scope.scope_type.as_str()));
                    values.push(Box::new(scope.scope_id.clone()));
                }
            }
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                values.iter().map(|value| value.as_ref()).collect();
            let rows = statement.query_map(params_vec.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut next_frontier = Vec::new();
            let mut rank = 0_u32;
            for row in rows {
                let (target_id, head_revision) = row?;
                if visited.insert(target_id.clone()) {
                    next_frontier.push(target_id.clone());
                    let revision_id =
                        RevisionId::from_value(&head_revision).map_err(EngineError::InvalidData)?;
                    graph_records.push(CandidateRecord {
                        occurrence_id: format!("graph:d{depth}:{target_id}"),
                        knowledge_id: KnowledgeId::from_value(&target_id)
                            .map_err(EngineError::InvalidData)?,
                        revision_id: Some(revision_id),
                        route: "graph".into(),
                        score_bits: (0.5 / (depth as f64 + 1.0)).to_bits(),
                        rank,
                        status: CandidateStatus::Emitted,
                        reason: None,
                        parent_occurrence_id: None,
                    });
                    rank += 1;
                }
            }
            frontier = next_frontier;
        }
        batch.records.extend(graph_records);
        batch.records.sort_by(|a, b| {
            a.route
                .cmp(&b.route)
                .then(a.rank.cmp(&b.rank))
                .then(a.knowledge_id.cmp(&b.knowledge_id))
        });
        Ok(())
    }

    fn current_commit(&self) -> Result<u64> {
        Ok(self.store.connection().query_row(
            "SELECT COALESCE(MAX(commit_seq),0) FROM canonical_commit",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64)
    }

    fn indexed_commit(&self) -> Result<Option<u64>> {
        self.store
            .connection()
            .query_row(
                "SELECT value FROM canonical_search_meta WHERE key='index_commit'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|value| {
                value
                    .parse::<u64>()
                    .map_err(|_| EngineError::InvalidData("invalid index commit".into()))
            })
            .transpose()
    }

    /// Snapshot for a (canonical commit, index commit) pair.
    ///
    /// Both matter: the canonical log decides what exists, the derived index decides what
    /// was searchable when the snapshot was taken. Keying only on the canonical commit
    /// would mix a chain generated from an older index with newer data.
    fn snapshot_for_commit(&self, commit: u64, index_commit: u64) -> Result<SnapshotId> {
        if let Some(id) = self.store.connection().query_row(
            "SELECT snapshot_id FROM canonical_snapshot WHERE commit_seq=?1 AND index_commit_seq=?2",
            params![commit as i64, index_commit as i64], |row| row.get::<_, String>(0),
        ).optional()? {
            return SnapshotId::from_value(id).map_err(EngineError::InvalidData);
        }
        let id = SnapshotId::new();
        self.store.connection().execute(
            "INSERT INTO canonical_snapshot(snapshot_id,commit_seq,index_commit_seq,created_at)
             VALUES (?1,?2,?3,?4)",
            params![
                id.as_str(),
                commit as i64,
                index_commit as i64,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(id)
    }

    /// 查询整体与 concept 的 name/alias 完全匹配的候选（精确匹配优先）。
    fn exact_name_alias_candidates(&self, query_text: &str) -> Result<Vec<(String, String)>> {
        let query = query_text.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut statement = self.store.connection().prepare(
            "SELECT ko.knowledge_id, ko.head_revision
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.state='active'
               AND (
                 json_extract(kr.payload_json,'$.value.name') = ?1
                 OR EXISTS (
                   SELECT 1 FROM json_each(json_extract(kr.payload_json,'$.value.aliases'))
                   WHERE value = ?1
                 )
               )
             LIMIT 8",
        )?;
        let rows = statement.query_map([query], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 批量查询一组 knowledge_id 中当前 active 的 id 集（实时，不走缓存）。
    /// 用于 chain 缓存命中时过滤已合并/已删除的幽灵对象。
    fn active_ids(&self, ids: &[String]) -> Result<std::collections::HashSet<String>> {
        if ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT knowledge_id FROM knowledge_object WHERE state='active' AND knowledge_id IN ({placeholders})"
        );
        let mut statement = self.store.connection().prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(ids.iter()), |row| {
            row.get::<_, String>(0)
        })?;
        let mut active = std::collections::HashSet::new();
        for row in rows {
            active.insert(row?);
        }
        Ok(active)
    }

    fn filter_retired_records(&self, batch: &mut CandidateBatch) -> Result<()> {
        let Some(scope) = &self.memory_scope else {
            return Ok(());
        };
        let ids: Vec<String> = batch
            .records
            .iter()
            .map(|record| record.knowledge_id.as_str().to_owned())
            .collect();
        let statuses = batch_recall_statuses(self.store, scope, &ids)?;
        batch.records.retain(|record| {
            statuses
                .get(record.knowledge_id.as_str())
                .copied()
                .unwrap_or(RecallStatus::Active)
                != RecallStatus::Retired
        });
        Ok(())
    }

    fn filter_retired_fused(&self, fused: Vec<FusedCandidate>) -> Result<FilteredFused> {
        let Some(scope) = &self.memory_scope else {
            return Ok((fused, None));
        };
        let ids: Vec<String> = fused
            .iter()
            .map(|candidate| candidate.knowledge_id.as_str().to_owned())
            .collect();
        let statuses = batch_recall_statuses(self.store, scope, &ids)?;
        let mut kept = Vec::with_capacity(fused.len());
        let mut decision_statuses = BTreeMap::new();
        for candidate in fused {
            let status = statuses
                .get(candidate.knowledge_id.as_str())
                .copied()
                .unwrap_or(RecallStatus::Active);
            if status == RecallStatus::Retired {
                continue;
            }
            decision_statuses.insert(
                candidate.knowledge_id.as_str().to_owned(),
                status.as_str().to_owned(),
            );
            kept.push(candidate);
        }
        Ok((kept, Some(decision_statuses)))
    }

    fn snapshot_commits(&self, snapshot: &SnapshotId) -> Result<(u64, u64)> {
        self.store
            .connection()
            .query_row(
                "SELECT commit_seq,index_commit_seq FROM canonical_snapshot WHERE snapshot_id=?1",
                [snapshot.as_str()],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
            )
            .map_err(Into::into)
    }

    fn find_chain(
        &self,
        snapshot: &SnapshotId,
        storage_key: &str,
        expected_format: Option<ChainFormat>,
    ) -> Result<Option<SearchChain>> {
        let value = self.store.connection().query_row(
            "SELECT chain_json FROM canonical_search_chain WHERE snapshot_id=?1 AND query_hash=?2",
            params![snapshot.as_str(), storage_key], |row| row.get::<_, String>(0),
        ).optional()?;
        let Some(json) = value else {
            return Ok(None);
        };
        let chain: SearchChain = serde_json::from_str(&json)?;
        if let Some(expected) = expected_format {
            // v4 fresh 与 v3 的 chain_key 在 G == epoch 时同值；格式不同视为缓存未命中，
            // 由上层重算并直接返回新算出的链（canonical_search_chain 落库为 INSERT OR IGNORE，
            // 不会覆盖占用同 storage_key 的旧格式行）。
            if chain_format(&chain)? != expected {
                return Ok(None);
            }
        }
        validate_chain_storage_key(&chain, storage_key)?;
        Ok(Some(chain))
    }

    fn load_chain(&self, snapshot: &SnapshotId, query_hash: &ContentHash) -> Result<SearchChain> {
        self.find_chain(snapshot, query_hash.as_str(), None)?
            .ok_or_else(|| EngineError::NotFound(format!("retained search chain {snapshot}")))
    }

    /// Select the newest retained generation for an explicit historical snapshot.
    /// The request hash already separates legacy/scoped identity; v2/v3/v4 chains
    /// deliberately share this lookup because SnapshotSelector::At predates G.
    fn find_latest_chain_for_request(
        &self,
        snapshot: &SnapshotId,
        request_hash: &ContentHash,
        request_scope: &Option<MemoryScope>,
    ) -> Result<Option<SearchChain>> {
        let json = self
            .store
            .connection()
            .query_row(
                "SELECT chain_json FROM canonical_search_chain
                 WHERE snapshot_id=?1 AND json_extract(chain_json,'$.query_hash')=?2
                 ORDER BY rowid DESC LIMIT 1",
                params![snapshot.as_str(), request_hash.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        json.map(|json| {
            let chain: SearchChain = serde_json::from_str(&json)?;
            chain_format(&chain)?;
            if chain.snapshot_id != *snapshot
                || chain.query_hash != request_hash.as_str()
                || chain.memory_scope != *request_scope
            {
                return Err(decision_conflict());
            }
            Ok(chain)
        })
        .transpose()
    }

    fn chain_is_active(&self, chain: &SearchChain) -> Result<bool> {
        // A cached chain is reusable only as a whole. Filtering it here would change
        // page boundaries while its decision cursor still names the unfiltered chain.
        let ids: Vec<String> = chain
            .documents
            .iter()
            .map(|doc| doc.knowledge_id.as_str().to_owned())
            .collect();
        let active = self.active_ids(&ids)?;
        Ok(chain
            .documents
            .iter()
            .all(|doc| active.contains(doc.knowledge_id.as_str())))
    }

    fn load_decision_chain(&self, cursor: &SearchCursor) -> Result<SearchChain> {
        let decision_id = cursor.decision_id.as_ref().ok_or_else(decision_conflict)?;
        let record = load_decision_record_on_connection(self.store.connection(), decision_id)?;
        if record.snapshot_id != cursor.snapshot_id {
            return Err(decision_conflict());
        }
        let format = chain_format(&record.chain)?;
        match format {
            ChainFormat::V2 => {
                if cursor.chain_key.is_some()
                    || cursor.format_version.is_some()
                    || record.query_hash != cursor.query_hash
                {
                    return Err(decision_conflict());
                }
            }
            ChainFormat::V3 | ChainFormat::V4 => {
                let expected_version = match format {
                    ChainFormat::V3 => SCOPED_CHAIN_FORMAT_VERSION,
                    ChainFormat::V4 => GENERATION_CHAIN_FORMAT_VERSION,
                    ChainFormat::V2 => unreachable!(),
                };
                if cursor.format_version != Some(expected_version)
                    || cursor.chain_key.as_deref() != Some(record.query_hash.as_str())
                    || record.chain.query_hash != cursor.query_hash
                {
                    return Err(decision_conflict());
                }
            }
        }
        if record.chain.memory_scope != cursor.memory_scope {
            return Err(decision_conflict());
        }
        Ok(record.chain)
    }
}

#[derive(Debug)]
struct PersistedDecision {
    snapshot_id: SnapshotId,
    query_hash: String,
    fusion_root: ArtifactRef,
    chain: SearchChain,
}

fn decision_conflict() -> EngineError {
    EngineError::InvalidState("DecisionConflict".into())
}

pub(crate) fn decision_attribution_error() -> EngineError {
    EngineError::InvalidData("memory event is not attributable to the supplied decision".into())
}

fn validate_decision_scope(chain: &SearchChain, event_scope: &MemoryScope) -> Result<()> {
    let Some(expected) = &chain.memory_scope else {
        // Legacy unscoped decisions retain their original attribution semantics.
        return Ok(());
    };
    let actual = MemoryScope::new(event_scope.scope_type, &event_scope.scope_id)?;
    if expected != &actual {
        return Err(decision_attribution_error());
    }
    Ok(())
}

fn load_decision_record_on_connection(
    connection: &rusqlite::Connection,
    decision_id: &DecisionId,
) -> Result<PersistedDecision> {
    let row = connection
        .query_row(
            "SELECT snapshot_id,query_hash,original_operation_id,fusion_root_json,chain_json
             FROM canonical_recall_decision WHERE decision_id=?1",
            [decision_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| EngineError::NotFound("retained recall decision".into()))?;
    let snapshot_id = SnapshotId::from_value(row.0).map_err(|_| decision_conflict())?;
    let original_operation_id = OperationId::from_value(row.2).map_err(|_| decision_conflict())?;
    let fusion_root: ArtifactRef = serde_json::from_str(&row.3).map_err(|_| decision_conflict())?;
    let chain: SearchChain = serde_json::from_str(&row.4).map_err(|_| decision_conflict())?;
    let storage_key = chain_storage_key(&chain)?;
    if chain.snapshot_id != snapshot_id
        || storage_key != row.1
        || chain.original_operation_id != original_operation_id
        || chain.fusion_root.hash != fusion_root.hash
        || decision_id_for_chain(&chain)? != *decision_id
    {
        return Err(decision_conflict());
    }
    Ok(PersistedDecision {
        snapshot_id,
        query_hash: row.1,
        fusion_root,
        chain,
    })
}

#[derive(Debug)]
struct ExposureEvidence {
    decision: PersistedDecision,
    run_slice: KnowledgeSlice,
    fused: Vec<FusedCandidate>,
}

fn artifact_attachments(
    connection: &rusqlite::Connection,
    operation_id: &OperationId,
) -> Result<Vec<ArtifactRef>> {
    let mut statement = connection.prepare(
        "SELECT artifact_id,hash,bytes,media_type FROM audit_artifacts
         WHERE operation_id=?1 AND kind='fusion_root'",
    )?;
    let rows = statement.query_map([operation_id.as_str()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut attachments = Vec::new();
    for row in rows {
        let (artifact_id, hash, bytes, media_type) = row?;
        attachments.push(ArtifactRef {
            artifact_id: ArtifactId::from_value(artifact_id).map_err(EngineError::InvalidData)?,
            hash: ContentHash::from_value(hash).map_err(EngineError::InvalidData)?,
            bytes: u64::try_from(bytes)
                .map_err(|_| EngineError::InvalidData("negative fusion artifact size".into()))?,
            media_type,
        });
    }
    Ok(attachments)
}

fn load_exposure_evidence(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    operation_id: &str,
) -> Result<ExposureEvidence> {
    (|| {
        let decision_id = DecisionId::from_value(decision_id).map_err(EngineError::InvalidData)?;
        let operation_id =
            OperationId::from_value(operation_id).map_err(EngineError::InvalidData)?;
        let decision = load_decision_record_on_connection(connection, &decision_id)?;
        let current_attachments = artifact_attachments(connection, &operation_id)?;
        if !current_attachments.contains(&decision.fusion_root) {
            return Err(decision_attribution_error());
        }
        let (snapshot_id, query_hash, slice_json) = connection
            .query_row(
                "SELECT snapshot_id,query_hash,slice_json FROM canonical_search_run
                 WHERE operation_id=?1",
                [operation_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(decision_attribution_error)?;
        if snapshot_id != decision.snapshot_id.as_str() || query_hash != decision.query_hash {
            return Err(decision_attribution_error());
        }
        let run_slice: KnowledgeSlice = serde_json::from_str(&slice_json)?;
        if run_slice.operation_id != operation_id || run_slice.snapshot_id != decision.snapshot_id {
            return Err(decision_attribution_error());
        }
        let fused: Vec<FusedCandidate> =
            serde_json::from_slice(&artifacts.get(&decision.fusion_root)?)?;
        Ok(ExposureEvidence {
            decision,
            run_slice,
            fused,
        })
    })()
    .map_err(|_| decision_attribution_error())
}

/// Long-term membership uses the decision's own artifact. Original operation ids
/// remain provenance only because audit retention may remove their attachments.
pub(crate) fn validate_decision_member(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    knowledge_id: &str,
    revision_id: &str,
    event_scope: &MemoryScope,
) -> Result<()> {
    (|| {
        let decision_id = DecisionId::from_value(decision_id).map_err(EngineError::InvalidData)?;
        let decision = load_decision_record_on_connection(connection, &decision_id)?;
        validate_decision_scope(&decision.chain, event_scope)?;
        let fused: Vec<FusedCandidate> =
            serde_json::from_slice(&artifacts.get(&decision.fusion_root)?)?;
        if fused.iter().any(|candidate| {
            candidate.knowledge_id.as_str() == knowledge_id
                && candidate.revision_id.as_str() == revision_id
        }) {
            Ok(())
        } else {
            Err(decision_attribution_error())
        }
    })()
    .map_err(|_| decision_attribution_error())
}

/// Validate that an event names an item on the persisted final page, not merely
/// a candidate hidden elsewhere in the full fusion artifact.
pub(crate) fn validate_decision_exposure(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    decision_id: &str,
    operation_id: &str,
    knowledge_id: &str,
    revision_id: &str,
    event_scope: &MemoryScope,
) -> Result<()> {
    let evidence = load_exposure_evidence(artifacts, connection, decision_id, operation_id)?;
    validate_decision_scope(&evidence.decision.chain, event_scope)?;
    let on_page = evidence.run_slice.items.iter().any(|item| {
        item.knowledge_id.as_str() == knowledge_id && item.revision_id.as_str() == revision_id
    });
    let in_fusion = evidence.fused.iter().any(|candidate| {
        candidate.knowledge_id.as_str() == knowledge_id
            && candidate.revision_id.as_str() == revision_id
    });
    if on_page && in_fusion {
        Ok(())
    } else {
        Err(decision_attribution_error())
    }
}

/// A typed SearchOutcome must describe exactly the page persisted under its own
/// operation. Re-fetching a page creates a new operation and therefore a new
/// exposure id; replaying the same SearchOutcome remains idempotent.
pub(crate) fn validate_search_outcome_exposure(
    artifacts: &ArtifactStore,
    connection: &rusqlite::Connection,
    outcome: &SearchOutcome,
    event_scope: &MemoryScope,
) -> Result<()> {
    let decision_id = outcome
        .decision_id
        .as_ref()
        .ok_or_else(decision_attribution_error)?;
    let evidence = load_exposure_evidence(
        artifacts,
        connection,
        decision_id.as_str(),
        outcome.operation_id.as_str(),
    )?;
    let epoch_matches = match chain_format(&evidence.decision.chain)? {
        // A pre-epoch v2 SearchOutcome has no field to compare; its chain format
        // already proves the legacy zero-epoch identity.
        ChainFormat::V2 => outcome.rank_state_epoch.unwrap_or(0) == 0,
        ChainFormat::V3 | ChainFormat::V4 => {
            outcome.rank_state_epoch == Some(chain_epoch(&evidence.decision.chain))
        }
    };
    if outcome.snapshot_id != evidence.decision.snapshot_id
        || outcome.fusion_root.hash != evidence.decision.fusion_root.hash
        || outcome.memory_scope != evidence.decision.chain.memory_scope
        || !epoch_matches
    {
        return Err(decision_attribution_error());
    }
    validate_decision_scope(&evidence.decision.chain, event_scope)?;
    let outcome_items: Vec<_> = outcome
        .slice
        .items
        .iter()
        .map(|item| (&item.knowledge_id, &item.revision_id))
        .collect();
    let run_items: Vec<_> = evidence
        .run_slice
        .items
        .iter()
        .map(|item| (&item.knowledge_id, &item.revision_id))
        .collect();
    if outcome_items != run_items {
        return Err(decision_attribution_error());
    }
    for item in &outcome.slice.items {
        if !evidence.fused.iter().any(|candidate| {
            candidate.knowledge_id == item.knowledge_id && candidate.revision_id == item.revision_id
        }) {
            return Err(decision_attribution_error());
        }
    }
    Ok(())
}

fn candidate_record(
    occurrence_id: String,
    id: &str,
    revision: &str,
    route: &str,
    score: f64,
    rank: usize,
) -> Result<CandidateRecord> {
    Ok(CandidateRecord {
        occurrence_id,
        knowledge_id: KnowledgeId::from_value(id).map_err(EngineError::InvalidData)?,
        revision_id: Some(RevisionId::from_value(revision).map_err(EngineError::InvalidData)?),
        route: route.into(),
        score_bits: score.to_bits(),
        rank: rank as u32,
        status: CandidateStatus::Emitted,
        reason: None,
        parent_occurrence_id: None,
    })
}

fn stage(
    name: &str,
    sequence: u32,
    input_count: u64,
    output_count: u64,
    rejected_count: u64,
    artifact_hash: Option<String>,
) -> StageSummary {
    StageSummary {
        stage: name.into(),
        sequence,
        input_count,
        output_count,
        rejected_count,
        artifact_hash,
    }
}

fn batch_recall_statuses(
    store: &Store,
    scope: &MemoryScope,
    ids: &[String],
) -> Result<BTreeMap<String, RecallStatus>> {
    let mut statuses = BTreeMap::new();
    for chunk in ids.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT knowledge_id,recall_status FROM canonical_memory_access_state
             WHERE scope_type=?1 AND scope_id=?2 AND knowledge_id IN ({placeholders})"
        );
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(scope.scope_type.as_str()),
            Box::new(scope.scope_id.clone()),
        ];
        values.extend(
            chunk
                .iter()
                .cloned()
                .map(|id| Box::new(id) as Box<dyn rusqlite::ToSql>),
        );
        let params: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| value.as_ref()).collect();
        let mut statement = store.connection().prepare(&sql)?;
        let rows = statement.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, status) = row?;
            statuses.insert(id, RecallStatus::parse(&status)?);
        }
    }
    Ok(statuses)
}

fn paginate(
    store: &Store,
    chain: &SearchChain,
    query: &QuerySpec,
    operation_id: &OperationId,
    offset: u64,
) -> Result<(KnowledgeSlice, EvidenceSet)> {
    let offset = usize::try_from(offset)
        .map_err(|_| EngineError::InvalidData("cursor offset exceeds platform".into()))?;
    if offset > chain.fused.len() {
        return Err(EngineError::InvalidData(
            "cursor offset exceeds result count".into(),
        ));
    }
    let documents: BTreeMap<_, _> = chain
        .documents
        .iter()
        .map(|document| (document.knowledge_id.clone(), document))
        .collect();
    let byte_budget = query
        .budget
        .max_bytes
        .min(u64::from(query.budget.max_tokens_estimate) * 4) as usize;
    // One batch lookup for the page instead of a query per item.
    let page_ids: Vec<String> = chain
        .fused
        .iter()
        .skip(offset)
        .take(query.budget.max_items as usize)
        .map(|candidate| candidate.knowledge_id.as_str().to_owned())
        .collect();
    let integrity = crate::integrity::batch_integrity(store, &page_ids)?;
    let domains = crate::domain::batch_domains(store, &page_ids)?;
    let current_recall_statuses = match &chain.memory_scope {
        Some(scope) => batch_recall_statuses(store, scope, &page_ids)?,
        None => BTreeMap::new(),
    };
    let mut end = offset;
    let mut items = Vec::new();
    let mut budget_items = Vec::new();
    let mut slice = KnowledgeSlice {
        slice_id: format!(
            "slice_{}",
            ContentHash::from_bytes(operation_id.to_string().as_bytes()).hex_suffix()
        ),
        operation_id: operation_id.clone(),
        snapshot_id: chain.snapshot_id.clone(),
        items: vec![],
        selected_relations: vec![],
        coverage: SliceCoverage {
            returned: 0,
            omitted: 0,
            complete: false,
            truncation_reason: None,
        },
        next_cursor: None,
    };
    while end < chain.fused.len() && items.len() < query.budget.max_items as usize {
        let candidate = &chain.fused[end];
        let document = documents
            .get(&candidate.knowledge_id)
            .ok_or_else(|| EngineError::InvalidData("candidate missing document".into()))?;
        let base_guidance = guidance_for(
            integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(grounding, _)| grounding.as_str()),
            integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(_, usability)| *usability),
        );
        let current_status = chain.memory_scope.as_ref().map(|_| {
            current_recall_statuses
                .get(candidate.knowledge_id.as_str())
                .copied()
                .unwrap_or(RecallStatus::Active)
                .as_str()
                .to_owned()
        });
        let original_status = chain.memory_scope.as_ref().map(|_| {
            chain
                .decision_recall_statuses
                .as_ref()
                .and_then(|statuses| statuses.get(candidate.knowledge_id.as_str()))
                .cloned()
                .unwrap_or_else(|| "active".into())
        });
        let item = KnowledgeItem {
            knowledge_id: candidate.knowledge_id.clone(),
            revision_id: candidate.revision_id.clone(),
            kind: match document.kind.as_str() {
                "concept" => gswiki_domain::KnowledgeKind::Concept,
                "topic" => gswiki_domain::KnowledgeKind::Topic,
                _ => gswiki_domain::KnowledgeKind::Assertion,
            },
            title: document.title.clone(),
            summary: clip(&document.summary, 512),
            grounding: integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(grounding, _)| grounding.clone()),
            usability: integrity
                .get(candidate.knowledge_id.as_str())
                .map(|(_, usability)| *usability),
            relevance: Some(candidate.relevance),
            direct_relevance: Some(candidate.direct_relevance),
            match_routes: candidate.match_routes.clone(),
            domains: domains
                .get(candidate.knowledge_id.as_str())
                .cloned()
                .unwrap_or_default(),
            recall_status: current_status.clone(),
            guidance: Some(guidance_with_recall_status(
                base_guidance.clone(),
                current_status.as_deref(),
            )),
        };
        let mut budget_item = item.clone();
        budget_item.recall_status = original_status.clone();
        budget_item.guidance = Some(guidance_with_recall_status(
            base_guidance,
            original_status.as_deref(),
        ));
        items.push(item);
        budget_items.push(budget_item);
        end += 1;
        slice.items = items.clone();
        slice.next_cursor = next_cursor(chain, end)?;
        // Page packing is pinned to decision-time annotations. Current retire/restore
        // labels never move an already-issued cursor's item boundaries.
        if serde_json::to_vec(&budget_items)?.len() > byte_budget {
            items.pop();
            budget_items.pop();
            end -= 1;
            if items.is_empty() {
                return Err(EngineError::InvalidData(
                    "byte/token budget is too small for one complete item".into(),
                ));
            }
            break;
        }
    }
    slice.items = items;
    slice.next_cursor = next_cursor(chain, end)?;
    let mut budget_slice = slice.clone();
    budget_slice.items = budget_items;
    if serde_json::to_vec(&budget_slice)?.len() > byte_budget {
        return Err(EngineError::InvalidData(
            "cursor exceeds byte budget".into(),
        ));
    }
    slice.coverage = SliceCoverage {
        returned: slice.items.len() as u32,
        omitted: (chain.fused.len() - end) as u64,
        complete: end == chain.fused.len(),
        truncation_reason: (end < chain.fused.len()).then(|| "page_budget".into()),
    };
    Ok((
        slice,
        EvidenceSet {
            operation_id: operation_id.clone(),
            snapshot_id: chain.snapshot_id.clone(),
            links: vec![],
            omitted: 0,
        },
    ))
}

fn next_cursor(chain: &SearchChain, end: usize) -> Result<Option<String>> {
    if end == chain.fused.len() {
        return Ok(None);
    }
    Ok(Some(encode_cursor(&SearchCursor {
        snapshot_id: chain.snapshot_id.clone(),
        query_hash: chain.query_hash.clone(),
        offset: end as u64,
        decision_id: Some(decision_id_for_chain(chain)?),
        chain_key: chain.chain_key.clone(),
        format_version: chain.format_version,
        memory_scope: chain.memory_scope.clone(),
    })?))
}

/// Turn fused candidates into the final order according to the selected ranker.
///
/// Every ranker shares one precomputed adjustment per candidate
/// (`authority × title match × readability`). A previous A/B let the rrf branch skip
/// those multipliers, so its win mixed a ranking change with a missing correction; they
/// are applied to every branch now.
///
/// `Rrf` keeps the weighted reciprocal-rank fusion order. `Activation` lets the six
/// retrieval dimensions multiply relevance. `Fusion` keeps the fused score as the base
/// and lets the dimensions modulate it only inside `[FUSION_FLOOR, FUSION_CEIL]`, so
/// trust and readability settle near-ties without inverting a large relevance gap.
fn apply_dimensions(
    store: &Store,
    fused: Vec<FusedCandidate>,
    query: &QuerySpec,
    ranker: Ranker,
    activation_ranked_at: Option<chrono::DateTime<Utc>>,
) -> Result<Vec<FusedCandidate>> {
    if fused.is_empty() {
        return Ok(fused);
    }
    let fused = filter_valid_window(store, fused, query)?;
    if fused.is_empty() {
        return Ok(fused);
    }
    let adjustments = prefetch_adjustments(store, &fused, &query.text)?;
    match ranker {
        Ranker::Rrf => {
            let mut ranked = fused;
            for candidate in &mut ranked {
                candidate.score *= adjustment_of(&adjustments, &candidate.knowledge_id);
            }
            sort_candidates(&mut ranked);
            Ok(ranked)
        }
        Ranker::Activation => rerank_with_dimensions_at(
            store,
            fused,
            query,
            &adjustments,
            true,
            activation_ranked_at.unwrap_or_else(Utc::now),
        ),
        Ranker::Fusion => rerank_with_dimensions(store, fused, query, &adjustments, false),
    }
}

/// Candidates beyond this window keep neutral dimension values: reading state, usage and
/// duplicate counts for thousands of candidates costs more than the tail is worth. The
/// shared adjustments are batched, so they cover every candidate.
const DIMENSION_WINDOW: usize = 200;

/// How far `Fusion` lets a dimension move a candidate relative to its relevance score.
const FUSION_FLOOR: f64 = 0.4;
const FUSION_CEIL: f64 = 1.25;

fn modulation_band(value: f64) -> f64 {
    value.clamp(FUSION_FLOOR, FUSION_CEIL)
}

fn adjustment_of(
    adjustments: &std::collections::HashMap<String, f64>,
    knowledge_id: &KnowledgeId,
) -> f64 {
    adjustments
        .get(knowledge_id.as_str())
        .copied()
        .unwrap_or(1.0)
}

fn sort_candidates(candidates: &mut [FusedCandidate]) {
    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.knowledge_id.cmp(&b.knowledge_id))
    });
}

/// Rank fused candidates with the six dimensions.
///
/// `multiply` reproduces the activation ranker (dimensions multiply relevance directly).
/// Otherwise this is `Fusion`: the dimensions multiply a clamped modulation of the
/// normalised fused score, so relevance remains the base order and trust/readability can
/// move a candidate by at most the `[FUSION_FLOOR, FUSION_CEIL]` band.
fn rerank_with_dimensions(
    store: &Store,
    fused: Vec<FusedCandidate>,
    query: &QuerySpec,
    adjustments: &std::collections::HashMap<String, f64>,
    multiply: bool,
) -> Result<Vec<FusedCandidate>> {
    rerank_with_dimensions_at(store, fused, query, adjustments, multiply, Utc::now())
}

fn rerank_with_dimensions_at(
    store: &Store,
    fused: Vec<FusedCandidate>,
    query: &QuerySpec,
    adjustments: &std::collections::HashMap<String, f64>,
    multiply: bool,
    ranked_at: chrono::DateTime<Utc>,
) -> Result<Vec<FusedCandidate>> {
    // Encoding specificity: the cue's own vocabulary names the context it was formed in.
    let query_domains: Vec<&str> = crate::domain::domains_from_text(&query.text);
    // Spreading activation: two candidates joined by a semantic edge describe one
    // subject, so both are more likely to be the cluster the cue is asking about.
    // Structural edges (co-occurrence, containment) do not count.
    let member_ids: Vec<String> = fused
        .iter()
        .map(|candidate| candidate.knowledge_id.as_str().to_owned())
        .collect();
    let mut connected: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if member_ids.len() > 1 {
        let placeholders = vec!["?"; member_ids.len()].join(",");
        let sql = format!(
            "SELECT subject_id, object_id FROM canonical_relation_dim
             WHERE predicate NOT IN ('CO_OCCURS','CONTAINS','DOCUMENTED_IN')
               AND subject_id IN ({placeholders}) AND object_id IN ({placeholders})"
        );
        let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::new();
        for id in &member_ids {
            bound.push(id);
        }
        for id in &member_ids {
            bound.push(id);
        }
        if let Ok(mut statement) = store.connection().prepare(&sql) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                for row in rows.flatten() {
                    connected.insert(row.0);
                    connected.insert(row.1);
                }
            }
        }
    }
    // Page-wide prefetch. Every dimension used to be a per-candidate query: 200
    // candidates times three lookups made a fresh query take 0.52s even after the title
    // index. Three IN queries replace 600.
    let page_ids: Vec<String> = fused
        .iter()
        .take(DIMENSION_WINDOW)
        .map(|candidate| candidate.knowledge_id.as_str().to_owned())
        .collect();
    let mut titles: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut states: std::collections::HashMap<String, (String, f64, String)> =
        std::collections::HashMap::new();
    let mut usages: std::collections::HashMap<String, (i64, String)> =
        std::collections::HashMap::new();
    let mut duplicate_counts: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();
    if !page_ids.is_empty() {
        let placeholders = vec!["?"; page_ids.len()].join(",");
        let bound: Vec<&dyn rusqlite::ToSql> = page_ids
            .iter()
            .map(|id| id as &dyn rusqlite::ToSql)
            .collect();

        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, title FROM canonical_search_document WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound.clone()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                titles = rows.flatten().collect();
            }
        }
        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, grounding, usability, conflict_state FROM canonical_claim_state WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound.clone()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, f64>(2)?,
                        row.get::<_, String>(3)?,
                    ),
                ))
            }) {
                states = rows.flatten().collect();
            }
        }
        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, access_count, last_accessed_at FROM canonical_access_stat WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i64>(1)?, row.get::<_, String>(2)?),
                ))
            }) {
                usages = rows.flatten().collect();
            }
        }
        // Duplicate titles for the whole page in one grouped query.
        let title_list: Vec<String> = titles.values().cloned().collect();
        if !title_list.is_empty() {
            let title_placeholders = vec!["?"; title_list.len()].join(",");
            let title_bound: Vec<&dyn rusqlite::ToSql> = title_list
                .iter()
                .map(|t| t as &dyn rusqlite::ToSql)
                .collect();
            let sql = format!(
                "SELECT title, COUNT(*) FROM canonical_search_document
                 WHERE kind='assertion' AND title IN ({title_placeholders}) GROUP BY title"
            );
            let mut totals: std::collections::HashMap<String, i64> =
                std::collections::HashMap::new();
            if let Ok(mut statement) = store.connection().prepare(&sql) {
                if let Ok(rows) = statement
                    .query_map(rusqlite::params_from_iter(title_bound), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })
                {
                    totals = rows.flatten().collect();
                }
            }
            for (id, title) in &titles {
                let total = totals.get(title).copied().unwrap_or(1);
                duplicate_counts.insert(id.clone(), (total - 1).max(0) as u32);
            }
        }
    }
    // The activation model expects `cue_match` on a 0..1 scale (its spread term is
    // 0..0.6) while fusion produces reciprocal-rank sums around 0.01-0.05. Normalise by
    // the slice's best cue so relevance and spread share one scale.
    let cue_reference = fused
        .iter()
        .map(|candidate| candidate.score)
        .fold(0.0_f64, f64::max)
        .max(f64::MIN_POSITIVE);
    let mut weighted = Vec::with_capacity(fused.len());
    for (rank_index, candidate) in fused.into_iter().enumerate() {
        // Ranking surfaces the head; the dimensions below cost a query each, so they are
        // applied to a bounded prefix and the tail keeps neutral values.
        let expensive = rank_index < DIMENSION_WINDOW;
        let domain_hit = if query_domains.is_empty() {
            false
        } else {
            let item_domains = if expensive {
                crate::domain::domain_of(store, candidate.knowledge_id.as_str())?
            } else {
                Vec::new()
            };
            item_domains
                .iter()
                .any(|domain| query_domains.iter().any(|wanted| wanted == domain))
        };
        let usage = usages
            .get(candidate.knowledge_id.as_str())
            .map(|(count, at)| {
                let days = chrono::DateTime::parse_from_rfc3339(at)
                    .map(|parsed| {
                        (ranked_at - parsed.with_timezone(&chrono::Utc))
                            .num_seconds()
                            .max(0) as f64
                            / 86_400.0
                    })
                    .unwrap_or(0.0);
                (*count as u32, days)
            });
        let claim_state =
            states
                .get(candidate.knowledge_id.as_str())
                .map(|(grounding, usability, conflict)| {
                    (grounding.clone(), *usability, conflict.clone())
                });
        let grounding = claim_state
            .as_ref()
            .map(|(grounding, _, _)| match grounding.as_str() {
                "well_corroborated" => crate::activation::Grounding::WellCorroborated,
                "corroborated" => crate::activation::Grounding::Corroborated,
                "single_source" => crate::activation::Grounding::SingleSource,
                _ => crate::activation::Grounding::Unsupported,
            });
        // Near-duplicates suppress each other. Counted from the precomputed page-wide
        // map instead of one full scan per candidate.
        let duplicates_in_slice = duplicate_counts
            .get(candidate.knowledge_id.as_str())
            .copied()
            .unwrap_or(0);
        let conflicted = claim_state
            .as_ref()
            .map(|(_, _, state)| state != "clear")
            .unwrap_or(false);
        let signal_input = crate::activation::Signals {
            cue_match: (candidate.score / cue_reference).clamp(0.0, 1.0),
            domain_hit,
            in_valid_window: Some(true),
            accessed_at_days: usage.map(|(_, days)| days),
            access_count: usage.map(|(count, _)| count).unwrap_or(0),
            review_interval_days: None,
            grounding,
            conflicted,
            usability: claim_state.as_ref().map(|(_, usability, _)| *usability),
            duplicates_in_slice,
            spread_paths: if connected.contains(candidate.knowledge_id.as_str()) {
                vec![crate::activation::SpreadPath {
                    hops: 1,
                    semantic: true,
                }]
            } else {
                Vec::new()
            },
        };
        let mut activation = crate::activation::activation(&signal_input);
        // Ablation sets a dimension back to neutral, then recomputes the total so the
        // comparison isolates that dimension instead of merely hiding it from the output.
        if ablated("base")
            || ablated("trust")
            || ablated("interference")
            || ablated("context")
            || ablated("spread")
        {
            if ablated("base") {
                activation.base_level = 1.0;
            }
            if ablated("trust") {
                activation.trust = 1.0;
            }
            if ablated("interference") {
                activation.interference = 1.0;
            }
            if ablated("context") {
                activation.context_match = 1.0;
            }
            if ablated("spread") {
                activation.spread = 0.0;
            }
            activation.total = activation.cue_match
                * activation.base_level
                * activation.context_match
                * activation.trust
                * activation.interference
                + activation.spread;
        }
        let adjustment = adjustment_of(adjustments, &candidate.knowledge_id);
        let cue = (candidate.score / cue_reference).clamp(0.0, 1.0);
        let score = if multiply {
            activation.total * adjustment
        } else {
            // Fusion keeps the relevance multipliers unbounded (a title hit and a readable
            // body are relevance, not trust) and bounds only the six dimensions, which are
            // the signals that should settle near-ties instead of reordering the page.
            let modulation = activation.trust * activation.interference * activation.context_match;
            cue * adjustment * modulation_band(modulation)
        };
        weighted.push(FusedCandidate { score, ..candidate });
    }
    sort_candidates(&mut weighted);
    Ok(weighted)
}

/// Signals that can be switched off for an ablation run.
///
/// Ablation is an evaluation tool, not a runtime option: unset means "no ablation". The
/// name is read at query time (not cached) so a single process can run a matrix by
/// setting the variable between runs.
pub const ABLATION_ENV: &str = "GSWIKI_ABLATION_DISABLE";

/// True when the failure is SQLite refusing a write on a read-only connection.
fn is_readonly_error(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
            if code.code == rusqlite::ErrorCode::ReadOnly
    )
}

/// 全量文档的共享引用（进程内多查询复用，避免重复加载）。
type SharedDocuments = std::sync::Arc<BTreeMap<KnowledgeId, SearchDocument>>;
type DocumentsCache = std::sync::Mutex<std::collections::HashMap<String, SharedDocuments>>;

/// 进程级文档缓存：库路径+index_commit → 全量文档（Arc 共享，避免重复加载）。
fn documents_cache() -> &'static DocumentsCache {
    static CACHE: std::sync::OnceLock<DocumentsCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn ablated(name: &str) -> bool {
    std::env::var(ABLATION_ENV)
        .map(|value| {
            value
                .split(',')
                .map(|item| item.trim().to_ascii_lowercase())
                .any(|item| item == name)
        })
        .unwrap_or(false)
}

/// Canonical description of the active ablation, for cache keys and run manifests.
pub fn ablation_description() -> String {
    let mut names = Vec::new();
    for name in [
        "base",
        "trust",
        "interference",
        "context",
        "spread",
        "readability",
        "title",
        "authority",
    ] {
        if ablated(name) {
            names.push(name.to_owned());
        }
    }
    names.join(",")
}

/// Batch the shared multipliers into two IN queries per chunk of candidates.
///
/// These were three single-row queries per candidate: a fresh query on a dense corpus
/// issued thousands of SQL round trips inside one search request.
fn prefetch_adjustments(
    store: &Store,
    fused: &[FusedCandidate],
    query: &str,
) -> Result<std::collections::HashMap<String, f64>> {
    let mut adjustments: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let ids: Vec<&str> = fused
        .iter()
        .map(|candidate| candidate.knowledge_id.as_str())
        .collect();
    for chunk in ids.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let bound: Vec<&dyn rusqlite::ToSql> =
            chunk.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, kind, summary, title FROM canonical_search_document WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound.clone()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    readability_value(
                        &row.get::<_, String>(1)?,
                        &row.get::<_, String>(2)?,
                    ),
                    title_match_value(&row.get::<_, String>(3)?, query),
                ))
            }) {
                for row in rows.flatten() {
                    let mut factor = row.1 * row.2;
                    if ablated("readability") || ablated("title") {
                        // Recompute with the ablated pieces neutral.
                        factor = 1.0;
                        if !ablated("readability") {
                            factor *= row.1;
                        }
                        if !ablated("title") {
                            factor *= row.2;
                        }
                    }
                    *adjustments.entry(row.0).or_insert(1.0) *= factor;
                }
            }
        }
        if let Ok(mut statement) = store.connection().prepare(&format!(
            "SELECT knowledge_id, authority FROM canonical_signal WHERE knowledge_id IN ({placeholders})"
        )) {
            if let Ok(rows) = statement.query_map(rusqlite::params_from_iter(bound), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            }) {
                for row in rows.flatten() {
                    if let Some(value) = row.1 {
                        if !ablated("authority") {
                            let weight = crate::signal::Authority::parse(&value).weight();
                            *adjustments.entry(row.0).or_insert(1.0) *= weight;
                        }
                    }
                }
            }
        }
    }
    Ok(adjustments)
}

/// Drop candidates that were not valid at the requested instant.
///
/// This is a correctness filter shared by both rankers, not a scoring dimension: a claim
/// that was not true at `valid_at` must not be returned just because its wording matches.
/// An unknown validity window is kept rather than silently dropped.
fn filter_valid_window(
    store: &Store,
    fused: Vec<FusedCandidate>,
    query: &QuerySpec,
) -> Result<Vec<FusedCandidate>> {
    let Some(at) = query.valid_at else {
        return Ok(fused);
    };
    let mut kept = Vec::with_capacity(fused.len());
    for candidate in fused {
        // Only a known-invalid claim is dropped; missing time data is not evidence of
        // expiry, but it is also no longer claimed as "valid".
        match crate::signal::validity_at(store, candidate.knowledge_id.as_str(), at) {
            Ok(crate::signal::Validity::Invalid) => {}
            _ => kept.push(candidate),
        }
    }
    Ok(kept)
}

/// Relevance multiplier for objects that actually carry readable text.
///
/// Concept objects are minted from document headings and never receive a body: no
/// summary, no relations, no section link. They are useful as facets but they cannot
/// answer a question, so a result the reader can read ranks above one it cannot.
fn readability_value(kind: &str, summary: &str) -> f64 {
    let summary_len = summary.trim().chars().count();
    // A body-less concept is the case this exists for; every other kind keeps full
    // weight so title-only topics and tagged assertions are not punished.
    if kind == "concept" && summary_len < 20 {
        return 0.2;
    }
    match summary_len {
        0 => 0.75,
        1..=19 => 0.85,
        _ => 1.0,
    }
}

/// Map the trust signals already attached to a result onto a caller action.
///
/// Deterministic on purpose: guidance must not depend on a model call, or the same
/// result would come back with different instructions on different days.
fn guidance_for(grounding: Option<&str>, usability: Option<f64>) -> String {
    let usability = usability.unwrap_or(0.5);
    match grounding {
        Some("well_corroborated") => "assert: multi-source, cite the object id",
        Some("corroborated") => "assert: corroborated, cite the object id",
        Some("single_source") if usability >= 0.7 => "assert with attribution: single source",
        Some("single_source") => "verify before asserting: single source, low usability",
        Some("unsupported") => "do not assert: no evidence attached, fetch or verify first",
        None => "unrated: integrity not computed, cite the object id",
        Some(_) => "verify before asserting",
    }
    .to_owned()
}

fn guidance_with_recall_status(base: String, recall_status: Option<&str>) -> String {
    if recall_status == Some("retired") {
        format!("{base}；历史项，不可作为当前记忆")
    } else {
        base
    }
}

/// Relevance multiplier from how completely the query covers the document title.
///
/// Returns 1.0 when the title is unknown, so objects without a title are not
/// penalised — only objects whose title actually matches are promoted.
fn title_match_value(title: &str, query: &str) -> f64 {
    let title = title.to_lowercase();
    if title.trim().is_empty() {
        return 1.0;
    }
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| token.chars().count() >= 2)
        .map(|token| token.to_lowercase())
        .collect();
    if terms.is_empty() {
        return 1.0;
    }
    // Word-boundary match for alphabetic terms: "art" must not match "cart" or "part".
    // CJK has no word spaces, so it keeps substring matching (a character sequence is the
    // word). Prefix matching is kept for stems ("retriev" -> "retrieval").
    let title_tokens: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let covered = terms
        .iter()
        .filter(|term| {
            if term.chars().any(|c| {
                ('\u{3400}'..='\u{4dbf}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)
            }) {
                title.contains(term.as_str())
            } else {
                title_tokens
                    .iter()
                    .any(|token| token == term || token.starts_with(term.as_str()))
            }
        })
        .count();
    if covered == terms.len() {
        // Full coverage: exact or near-exact title.
        1.8
    } else if covered * 2 >= terms.len() {
        1.3
    } else {
        1.0
    }
}

/// Build an OR expression from the trigrams of a CJK query.
///
/// FTS5's trigram tokenizer needs three-character tokens, so a long CJK phrase
/// only matches where the entire phrase occurs. Expanding to trigrams sets the
/// recall floor: any three-character overlap is better than an empty page.
fn cjk_trigram_expression(query: &str) -> Option<String> {
    let chars: Vec<char> = query
        .chars()
        .filter(|character| {
            ('\u{3400}'..='\u{4dbf}').contains(character)
                || ('\u{4e00}'..='\u{9fff}').contains(character)
        })
        .collect();
    if chars.len() < 3 {
        return None;
    }
    let mut terms: Vec<String> = Vec::new();
    for window in chars.windows(3) {
        let term: String = window.iter().collect();
        if !terms.contains(&term) {
            terms.push(term);
        }
        if terms.len() >= 8 {
            break;
        }
    }
    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .into_iter()
            .map(|term| format!("\"{term}\""))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

fn fuse(records: Vec<CandidateRecord>) -> Vec<FusedCandidate> {
    let mut builders: BTreeMap<KnowledgeId, FusionBuilder> = BTreeMap::new();
    for record in records {
        let Some(revision) = record.revision_id else {
            continue;
        };
        let builder = builders
            .entry(record.knowledge_id.clone())
            .or_insert_with(|| FusionBuilder {
                revision_id: revision.clone(),
                score: 0.0,
                direct_relevance: 0.0,
                match_routes: BTreeSet::new(),
                occurrence_ids: vec![],
            });
        builder.revision_id = revision;
        // Route weight: an FTS token match is stronger evidence than a LIKE
        // substring, and graph neighbours are weaker still. Unweighted RRF let a
        // long document that matched both FTS and LIKE outrank an exact title.
        let route_weight = match record.route.as_str() {
            // 精确匹配优先：name/alias 完全匹配的强信号（R84），
            // route_weight 远高于其他通道，确保精确匹配排最前（RRF 口径）。
            "exact" => 3.0,
            "fts5" => 1.0,
            "like" => 0.4,
            "vector" => 0.9,
            "graph" => 0.5,
            _ => 0.6,
        };
        let contribution = route_weight * (1.0 / (60.0 + f64::from(record.rank) + 1.0));
        builder.score += contribution;
        if matches!(record.route.as_str(), "exact" | "fts5" | "vector") {
            builder.direct_relevance += contribution;
        }
        builder.match_routes.insert(record.route);
        builder.occurrence_ids.push(record.occurrence_id);
    }
    let mut fused: Vec<_> = builders
        .into_iter()
        .map(|(knowledge_id, builder)| {
            let relevance = builder.score;
            FusedCandidate {
                knowledge_id,
                revision_id: builder.revision_id,
                score: relevance,
                relevance,
                direct_relevance: builder.direct_relevance,
                match_routes: builder.match_routes.into_iter().collect(),
                occurrence_ids: builder.occurrence_ids,
            }
        })
        .collect();
    fused.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.knowledge_id.cmp(&b.knowledge_id))
    });
    fused
}

fn plan_query(query: &str) -> QueryPlan {
    let mut plan = QueryPlan::default();
    let mut seen = HashSet::new();
    let mut segment = String::new();
    let mut segment_kind = None;
    for character in query.chars() {
        if !character.is_alphanumeric() && !is_cjk(character) {
            flush_segment(&mut segment, &mut segment_kind, &mut plan, &mut seen);
            continue;
        }
        let cjk = is_cjk(character);
        if segment_kind.is_some() && segment_kind != Some(cjk) {
            flush_segment(&mut segment, &mut segment_kind, &mut plan, &mut seen);
        }
        segment_kind = Some(cjk);
        segment.push(character);
    }
    flush_segment(&mut segment, &mut segment_kind, &mut plan, &mut seen);
    plan
}

fn flush_segment(
    segment: &mut String,
    kind: &mut Option<bool>,
    plan: &mut QueryPlan,
    seen: &mut HashSet<String>,
) {
    let value = std::mem::take(segment);
    if let (false, Some(cjk)) = (value.is_empty(), *kind) {
        push_segment(&value, cjk, plan, seen);
    }
    *kind = None;
}

fn push_segment(segment: &str, cjk: bool, plan: &mut QueryPlan, seen: &mut HashSet<String>) {
    if !cjk {
        let lowered = segment.to_lowercase();
        let route = if lowered.chars().count() >= 3 {
            "fts"
        } else {
            "like"
        };
        if seen.insert(format!("{route}:{lowered}")) {
            if route == "fts" {
                plan.fts_terms.push(lowered);
            } else {
                plan.like_terms.push(lowered);
            }
        }
        return;
    }
    let chars: Vec<char> = segment.chars().collect();
    if chars.len() < 3 {
        if seen.insert(format!("like:{segment}")) {
            plan.like_terms.push(segment.into());
        }
    } else if chars.len() <= 8 {
        if seen.insert(format!("fts:{segment}")) {
            plan.fts_terms.push(segment.into());
        }
    } else {
        for index in 0..=chars.len() - 3 {
            let term: String = chars[index..index + 3].iter().collect();
            if seen.insert(format!("fts:{term}")) {
                plan.fts_terms.push(term);
            }
            if plan.fts_terms.len() >= 12 {
                break;
            }
        }
        let tail: String = chars[chars.len() - 3..].iter().collect();
        if seen.insert(format!("fts:{tail}")) {
            plan.fts_terms.push(tail);
        }
    }
}

fn is_cjk(c: char) -> bool {
    ('\u{3400}'..='\u{4dbf}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)
}

fn normalize_bm25(value: f64) -> f64 {
    let raw = -value;
    if raw <= 0.0 {
        0.3
    } else {
        0.3 + 0.7 * raw / (raw + 1.0)
    }
}

/// Derive a human title and a short summary from claim text.
///
/// Strips a leading `[A > B > C]` breadcrumb and uses its leaf as the title,
/// keeping the surrounding provenance out of the title slot. Documents then rank
/// by their own heading instead of by which file they came from.
/// Remove a leading `[Doc > Section > Leaf]` breadcrumb from searchable claim text.
///
/// Canonical keeps the original claim (history is not rewritten); the projection drops
/// the structural prefix so it cannot masquerade as content.
fn strip_breadcrumb(claim: &str) -> String {
    let trimmed = claim.trim_start();
    let Some(rest) = trimmed.strip_prefix('[') else {
        return claim.to_owned();
    };
    let Some(end) = rest.find(']') else {
        return claim.to_owned();
    };
    if end > 300 {
        return claim.to_owned();
    }
    let body = rest[end + 1..].trim_start_matches(['\n', '\r']);
    if body.trim().is_empty() {
        return claim.to_owned();
    }
    body.to_owned()
}

fn readable_title(claim: &str) -> (String, String) {
    // A title is one line. Claim text that opens with a heading followed by
    // metadata would otherwise put the whole preamble in the title slot.
    let first_line = claim
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let trimmed = first_line;
    let (title, body) = if let Some(rest) = trimmed.strip_prefix('[') {
        match rest.find(']') {
            Some(end) if end <= 300 => {
                let path = &rest[..end];
                let leaf = path
                    .split('>')
                    .map(str::trim)
                    .rfind(|segment| !segment.is_empty())
                    .unwrap_or("");
                let body = rest[end + 1..].trim_start();
                if leaf.is_empty() {
                    (clip(trimmed, 80), trimmed)
                } else {
                    (clip(leaf, 80), body)
                }
            }
            _ => (clip(trimmed, 80), trimmed),
        }
    } else {
        (clip(trimmed, 80), trimmed)
    };
    let title = title.trim_start_matches('#').trim().to_owned();
    let title = if title.is_empty() {
        clip(trimmed, 80)
    } else {
        title
    };
    (title, clip(body, 512))
}

/// Condense claim text into a readable result excerpt.
///
/// Exported claim text carries markdown emphasis, link-only bullet lists, code
/// fence fragments and a metadata preamble. None of that reads as a summary, so
/// it is skipped line by line and the first real prose is kept.
/// Clean reading context for one knowledge object.
struct SectionContext {
    content: String,
    /// Heading this body belongs to, when the source recorded one. Used as the readable
    /// title of an imported claim instead of the breadcrumb that used to be embedded in
    /// the claim text itself.
    heading: Option<String>,
}

/// Section bodies keyed by heading, used to summarise heading-derived concepts.
///
/// When a heading appears more than once the longest body wins: it carries the most
/// usable prose, and any of them describes the same named thing.
fn load_heading_context(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<std::collections::HashMap<String, SectionContext>> {
    let mut statement = transaction.prepare(
        "SELECT heading, content FROM (
             SELECT TRIM(heading) AS heading, content FROM canonical_document_section
             WHERE TRIM(COALESCE(heading,'')) <> '' AND LENGTH(TRIM(content)) >= 40
             UNION ALL
             SELECT TRIM(heading), content FROM canonical_imported_section
             WHERE TRIM(heading) <> '' AND LENGTH(TRIM(content)) >= 40
         )",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut map: std::collections::HashMap<String, SectionContext> =
        std::collections::HashMap::new();
    for row in rows {
        let (heading, content) = row?;
        match map.get(&heading) {
            Some(existing) if existing.content.len() >= content.len() => {}
            _ => {
                map.insert(
                    heading.clone(),
                    SectionContext {
                        content,
                        heading: Some(heading),
                    },
                );
            }
        }
    }
    Ok(map)
}

fn load_section_context(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<std::collections::HashMap<String, SectionContext>> {
    // Imported source documents plus legacy document sections: both are bodies a
    // reader can actually read, and either can be the text behind a claim.
    let mut statement = transaction.prepare(
        "SELECT knowledge_id, heading, content FROM (
             SELECT knowledge_id, heading, content FROM canonical_document_section
             WHERE knowledge_id IS NOT NULL
             UNION ALL
             SELECT knowledge_id, heading, content FROM canonical_imported_section
         )",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (knowledge_id, heading, content) = row?;
        map.entry(knowledge_id).or_insert(SectionContext {
            content,
            heading: heading.filter(|heading| !heading.trim().is_empty()),
        });
    }
    Ok(map)
}

fn clean_excerpt(claim: &str) -> String {
    // Drop a leading `[Doc > Section]` breadcrumb so it never reaches the card.
    let claim = {
        let trimmed = claim.trim_start();
        match trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.find(']').map(|end| (rest, end)))
        {
            Some((rest, end)) if end <= 300 => rest[end + 1..].trim_start(),
            _ => trimmed,
        }
    };
    let mut prose: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut code_seen = false;
    for raw in claim.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            code_seen = true;
            continue;
        }
        if in_fence {
            continue;
        }
        if line.is_empty() {
            if !prose.is_empty() {
                break;
            }
            continue;
        }
        // Headings, horizontal rules and table rows are structure, not prose.
        if line.starts_with('#') || line.starts_with("---") || line.starts_with('|') {
            continue;
        }
        // `key: value` metadata and `[label]` markers.
        if let Some((key, _)) = line.split_once(':') {
            let key = key.trim();
            if !key.is_empty()
                && key.chars().count() <= 24
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ')
            {
                continue;
            }
        }
        if line.starts_with('[') && line.ends_with(']') {
            continue;
        }
        // Bullet lists that are only links add no meaning once links are stripped.
        let stripped = line.trim_start_matches(['-', '*', '>', ' ']);
        if stripped.starts_with('[') || stripped.contains("](http") {
            let without_links = strip_links(stripped);
            if without_links.trim().is_empty() {
                continue;
            }
        }
        prose.push(strip_links(line));
        if prose.len() >= 3 {
            break;
        }
    }
    let joined = prose.join(" ");
    let condensed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if condensed.is_empty() {
        if code_seen {
            return "[代码片段]".to_owned();
        }
        return String::new();
    }
    clip(&condensed, 240)
}

/// Replace `[text](url)` with `text` and bare URLs with a marker.
fn strip_links(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(close) = after.find(']') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let label = &after[..close];
        let tail = &after[close + 1..];
        if let Some(inner) = tail.strip_prefix('(') {
            if let Some(end) = inner.find(')') {
                out.push_str(label);
                rest = &inner[end + 1..];
                continue;
            }
        }
        out.push_str(&rest[start..start + 1 + close + 1]);
        rest = tail;
    }
    out.push_str(rest);
    // Bare URLs are noise in a card.
    out.split_whitespace()
        .filter(|token| !token.starts_with("http"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Write one object into the incremental search index.
///
/// Shared with the outbox worker. The original inline version read untyped JSON keys
/// (`payload["name"]`) that a serde-tagged `CanonicalPayload` does not expose, so every
/// incrementally indexed object was stored with an empty title and summary while the full
/// rebuild produced readable rows. Going through the typed payload keeps both paths equal.
pub(crate) fn index_object(
    connection: &Connection,
    knowledge_id: &str,
    commit_seq: i64,
) -> Result<()> {
    let (revision_id, kind, payload_json): (String, String, String) = connection.query_row(
        "SELECT kr.revision_id, ko.kind, kr.payload_json
             FROM knowledge_object ko
             JOIN knowledge_revision kr ON kr.revision_id = ko.head_revision
             WHERE ko.knowledge_id = ?1 AND ko.state = 'active'",
        [knowledge_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let document = document_from_payload(
        KnowledgeId::from_value(knowledge_id).map_err(EngineError::InvalidData)?,
        RevisionId::from_value(revision_id).map_err(EngineError::InvalidData)?,
        kind,
        serde_json::from_str(&payload_json)?,
        None,
        &std::collections::HashMap::new(),
    )?;
    connection.execute(
        "INSERT INTO canonical_search_document(
            knowledge_id, revision_id, kind, title, summary, search_text, commit_seq
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(knowledge_id) DO UPDATE SET
            revision_id = excluded.revision_id,
            kind = excluded.kind,
            title = excluded.title,
            summary = excluded.summary,
            search_text = excluded.search_text,
            commit_seq = excluded.commit_seq",
        params![
            document.knowledge_id.as_str(),
            document.revision_id.as_str(),
            document.kind,
            document.title,
            document.summary,
            document.search_text,
            commit_seq
        ],
    )?;
    connection.execute(
        "DELETE FROM canonical_search_fts WHERE knowledge_id = ?1",
        [knowledge_id],
    )?;
    connection.execute(
        "INSERT INTO canonical_search_fts(content, knowledge_id, revision_id) VALUES (?1, ?2, ?3)",
        params![
            document.search_text,
            document.knowledge_id.as_str(),
            document.revision_id.as_str()
        ],
    )?;
    Ok(())
}

fn document_from_payload(
    knowledge_id: KnowledgeId,
    revision_id: RevisionId,
    kind: String,
    payload: CanonicalPayload,
    context: Option<&SectionContext>,
    heading_context: &std::collections::HashMap<String, SectionContext>,
) -> Result<SearchDocument> {
    let (title, summary, search_text) = match payload {
        CanonicalPayload::Concept {
            name,
            aliases,
            summary,
        } => {
            // The payload usually has no summary: a concept is minted from a heading.
            // Fall back to the body under that heading so the reader shows prose
            // instead of "this revision has no summary".
            let summary = if summary.trim().is_empty() {
                heading_context
                    .get(name.trim())
                    .map(|section| clean_excerpt(&section.content))
                    .unwrap_or_default()
            } else {
                summary
            };
            let text = format!("{name} {} {summary}", aliases.join(" "));
            (name, summary, text)
        }
        CanonicalPayload::Topic { name, description } => {
            let description = if description.trim().is_empty() {
                heading_context
                    .get(name.trim())
                    .map(|section| clean_excerpt(&section.content))
                    .unwrap_or_default()
            } else {
                description
            };
            let text = format!("{name} {description}");
            (name, description, text)
        }
        CanonicalPayload::Assertion(assertion) => {
            if let Some(claim) = assertion.claim_text {
                // Claim text often opens with a flattened breadcrumb such as
                // `[Doc > Section > Leaf]`. Two problems: used raw as the title it makes
                // every passage from a document share the same prefix, and left in the
                // searchable text it duplicates the section heading — so a query that is
                // that heading matches verbatim, and evaluation cannot tell retrieval
                // from title echo. Keep the breadcrumb in Canonical (history) but not in
                // the derived index.
                let searchable = strip_breadcrumb(&claim);
                let (fallback_title, _body) = readable_title(&searchable);
                let title = context
                    .and_then(|section| section.heading.clone())
                    .filter(|heading| !heading.trim().is_empty())
                    .unwrap_or(fallback_title);
                // Prefer reconstructed document prose; fall back to the claim.
                let summary = match context {
                    Some(section) => clean_excerpt(&section.content),
                    None => clean_excerpt(&searchable),
                };
                let text = searchable;
                (title, summary, text)
            } else if let Some(relation) = assertion.relation {
                let literals = relation
                    .participants
                    .iter()
                    .map(|participant| match &participant.target {
                        gswiki_domain::ParticipantTarget::Knowledge { id, .. } => id.to_string(),
                        gswiki_domain::ParticipantTarget::Literal { value, .. } => value.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let title = relation.predicate_id.clone();
                let summary = format!("{} {literals}", relation.predicate_id);
                (title, summary.clone(), summary)
            } else {
                return Err(EngineError::InvalidData(
                    "assertion has no searchable payload".into(),
                ));
            }
        }
    };
    Ok(SearchDocument {
        knowledge_id,
        revision_id,
        kind,
        title,
        summary,
        search_text,
    })
}

/// Bump whenever retrieval or ranking logic changes.
///
/// Cached chains are keyed by query hash, so without this a scoring change keeps
/// serving the previous ordering for every already-seen query — the fix looks
/// broken until the cache is cleared by hand. 13 split the ranker into two selectable
/// branches, so chains written by the old code must not be served to either one. 14
/// normalised the activation cue before it meets the spread term. 15 added the fusion
/// ranker and put the index version and embedder identity into the hash. 16 stopped
/// clamping the relevance multipliers in fusion; only the six dimensions are bounded.
/// 17 widened the dimension band so an unsupported claim is actually demoted. 20 retains
/// raw RRF relevance and route provenance alongside the final ranker score. 21 separates
/// direct-only RRF from indirect LIKE/graph contributions for automatic-injection gates.
const RANKING_VERSION: u32 = 21;

/// Reported in evaluation manifests so two runs can be compared only when the ranking
/// algorithm is the same.
pub fn ranking_version() -> u32 {
    RANKING_VERSION
}

/// Retrieval parameters that are part of the ranking contract, exposed so the
/// capabilities document describes the bounds the engine actually uses.
pub fn retrieval_params() -> serde_json::Value {
    serde_json::json!({
        "ranking_version": RANKING_VERSION,
        "index_version": INDEX_VERSION,
        "dimension_window": DIMENSION_WINDOW,
        "graph_candidates_per_hop": MAX_GRAPH_CANDIDATES,
        "replay_threshold": REBUILD_PENDING_THRESHOLD,
        "fusion_band": {"floor": FUSION_FLOOR, "ceil": FUSION_CEIL},
    })
}

/// Bump when index *content* derivation changes (title rules, search text shape).
/// Without this, a reindex is a no-op whenever the object commit is unchanged. 11
/// because the incremental outbox path now derives title/summary from the typed payload
/// (it used to store empty strings), so rows written by it must be rebuilt. 12 removed
/// the duplicated breadcrumb/section heading from searchable claim text.
const INDEX_VERSION: &str = "13";

fn query_hash(query: &QuerySpec, ranker: Ranker, embedder: Option<&str>) -> Result<ContentHash> {
    Ok(ContentHash::from_bytes(&serde_json::to_vec(&json!({
        "ranking": RANKING_VERSION,
        // The ranker changes the order, so a chain cached under one must not be reused by
        // the other; without this the A/B comparison would silently read one ranker twice.
        "ranker": ranker.as_str(),
        // Index content is derived, not covered by `canonical_commit`: rebuilding the
        // projection must invalidate cached chains or a fixed title keeps coming back stale.
        "index": INDEX_VERSION,
        "embedder": embedder,
        // Ablation changes the order, so a cached chain must not cross variants.
        "ablation": ablation_description(),
        "text": query.text, "as_of_recorded": query.as_of_recorded,
        "valid_at": query.valid_at, "relation_allowlist": query.relation_allowlist,
        "max_depth": query.max_depth, "budget": query.budget, "detail": query.detail,
    }))?))
}

fn request_hash_for_scope(
    static_hash: &ContentHash,
    scope: Option<&MemoryScope>,
) -> Result<ContentHash> {
    match scope {
        Some(scope) => Ok(ContentHash::from_bytes(&serde_json::to_vec(&(
            static_hash.as_str(),
            scope,
        ))?)),
        None => Ok(static_hash.clone()),
    }
}

fn chain_key_for_scope(
    request_hash: &ContentHash,
    scope: Option<&MemoryScope>,
    epoch: u64,
) -> Result<ContentHash> {
    Ok(ContentHash::from_bytes(&serde_json::to_vec(&(
        request_hash.as_str(),
        scope,
        epoch,
    ))?))
}

fn chain_key_for_generation(
    request_hash: &ContentHash,
    scope: Option<&MemoryScope>,
    generation: u64,
    activation_ranked_at: Option<chrono::DateTime<Utc>>,
) -> Result<ContentHash> {
    match activation_ranked_at {
        Some(ranked_at) => Ok(ContentHash::from_bytes(&serde_json::to_vec(&(
            request_hash.as_str(),
            scope,
            generation,
            ranked_at.to_rfc3339(),
        ))?)),
        None => chain_key_for_scope(request_hash, scope, generation),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainFormat {
    V2,
    V3,
    V4,
}

fn chain_format(chain: &SearchChain) -> Result<ChainFormat> {
    match chain.format_version {
        None if chain.chain_key.is_none()
            && chain.rank_state_epoch.is_none()
            && chain.memory_scope.is_none()
            && chain.ranked_at.is_none() =>
        {
            Ok(ChainFormat::V2)
        }
        Some(SCOPED_CHAIN_FORMAT_VERSION)
            if chain.chain_key.is_some()
                && chain.rank_state_epoch.is_some()
                && chain.ranked_at.is_none() =>
        {
            if let Some(scope) = &chain.memory_scope {
                let normalized = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
                if normalized != *scope {
                    return Err(decision_conflict());
                }
            }
            Ok(ChainFormat::V3)
        }
        Some(GENERATION_CHAIN_FORMAT_VERSION)
            if chain.chain_key.is_some() && chain.rank_state_epoch.is_some() =>
        {
            if let Some(scope) = &chain.memory_scope {
                let normalized = MemoryScope::new(scope.scope_type, &scope.scope_id)?;
                if normalized != *scope {
                    return Err(decision_conflict());
                }
            }
            Ok(ChainFormat::V4)
        }
        _ => Err(decision_conflict()),
    }
}

fn chain_storage_key(chain: &SearchChain) -> Result<String> {
    match chain_format(chain)? {
        ChainFormat::V2 => Ok(chain.query_hash.clone()),
        ChainFormat::V3 | ChainFormat::V4 => chain.chain_key.clone().ok_or_else(decision_conflict),
    }
}

fn validate_chain_storage_key(chain: &SearchChain, expected: &str) -> Result<()> {
    if chain_storage_key(chain)? != expected {
        return Err(decision_conflict());
    }
    Ok(())
}

fn chain_epoch(chain: &SearchChain) -> u64 {
    chain.rank_state_epoch.unwrap_or(0)
}

const DECISION_ID_DOMAIN_V2: &[u8] = b"gswiki.decision.v2\0";
const DECISION_ID_DOMAIN_V3: &[u8] = b"gswiki.decision.v3\0";
const DECISION_ID_DOMAIN_V4: &[u8] = b"gswiki.decision.v4\0";

/// Derive logical identity from the complete retained-chain key. Concurrent cold
/// computations and whichever chain wins persistence therefore return the same ID.
fn decision_id_for_chain(chain: &SearchChain) -> Result<DecisionId> {
    let (domain, chain_key) = match chain_format(chain)? {
        ChainFormat::V2 => (DECISION_ID_DOMAIN_V2, chain.query_hash.as_str()),
        ChainFormat::V3 => (
            DECISION_ID_DOMAIN_V3,
            chain.chain_key.as_deref().ok_or_else(decision_conflict)?,
        ),
        ChainFormat::V4 => (
            DECISION_ID_DOMAIN_V4,
            chain.chain_key.as_deref().ok_or_else(decision_conflict)?,
        ),
    };
    let mut material = Vec::with_capacity(
        domain.len()
            + chain.snapshot_id.as_str().len()
            + 1
            + chain_key.len()
            + 1
            + chain.fusion_root.hash.as_str().len(),
    );
    material.extend_from_slice(domain);
    material.extend_from_slice(chain.snapshot_id.as_str().as_bytes());
    material.push(0);
    material.extend_from_slice(chain_key.as_bytes());
    material.push(0);
    material.extend_from_slice(chain.fusion_root.hash.as_str().as_bytes());
    let hash = ContentHash::from_bytes(&material);
    DecisionId::from_value(format!("dec_{}", hash.hex_suffix())).map_err(EngineError::InvalidData)
}

fn encode_cursor(cursor: &SearchCursor) -> Result<String> {
    Ok(hex::encode(serde_json::to_vec(cursor)?))
}

fn decode_cursor(value: &str) -> Result<SearchCursor> {
    let bytes =
        hex::decode(value).map_err(|_| EngineError::InvalidData("cursor is not hex".into()))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Cursor validation always uses the epoch-independent request identity. Rank
/// epochs may select a new chain for a fresh query, but must not invalidate the
/// static identity of an already-issued decision cursor.
fn validate_cursor_request_identity(
    cursor: &SearchCursor,
    query: &QuerySpec,
    request_hash: &ContentHash,
    request_scope: &Option<MemoryScope>,
) -> Result<()> {
    if cursor.query_hash != request_hash.as_str() {
        return Err(EngineError::InvalidData(
            "cursor query hash mismatch".into(),
        ));
    }
    if let SnapshotSelector::At(requested) = &query.snapshot {
        if requested != &cursor.snapshot_id {
            return Err(EngineError::InvalidData("cursor snapshot mismatch".into()));
        }
    }
    let cursor_scope = cursor
        .memory_scope
        .as_ref()
        .map(|scope| MemoryScope::new(scope.scope_type, &scope.scope_id))
        .transpose()?;
    if cursor_scope != *request_scope {
        return Err(EngineError::InvalidData(
            "cursor memory scope mismatch".into(),
        ));
    }
    match (&cursor.decision_id, cursor.format_version) {
        (None, None) => {
            if request_scope.is_some()
                || cursor.chain_key.is_some()
                || cursor.memory_scope.is_some()
            {
                return Err(EngineError::InvalidData(
                    "legacy cursor requires legacy unscoped search".into(),
                ));
            }
        }
        (Some(_), None) => {
            if request_scope.is_some()
                || cursor.chain_key.is_some()
                || cursor.memory_scope.is_some()
            {
                return Err(EngineError::InvalidData(
                    "v2 cursor requires legacy unscoped search".into(),
                ));
            }
        }
        (Some(_), Some(SCOPED_CHAIN_FORMAT_VERSION)) => {
            if cursor.chain_key.is_none() {
                return Err(EngineError::InvalidData(
                    "v3 cursor is missing chain_key".into(),
                ));
            }
        }
        (Some(_), Some(GENERATION_CHAIN_FORMAT_VERSION)) => {
            if cursor.chain_key.is_none() {
                return Err(EngineError::InvalidData(
                    "v4 cursor is missing chain_key".into(),
                ));
            }
        }
        _ => {
            return Err(EngineError::InvalidData(
                "cursor format/decision mismatch".into(),
            ));
        }
    }
    Ok(())
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn clip(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.into();
    }
    value.chars().take(max_chars).collect::<String>() + "…"
}

fn put_json<T: Serialize>(
    artifacts: &ArtifactStore,
    value: &T,
    media_type: &str,
) -> Result<ArtifactRef> {
    artifacts.put(&serde_json::to_vec(value)?, media_type)
}

#[cfg(test)]
mod ghost_newpath_tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    /// 盲区验证：generate_chain 新生成路径（new_index）在对象被物理删除
    /// （索引未重建、文档缓存陈旧）时，是否也会返回幽灵对象？
    #[test]
    fn new_chain_also_filters_ghost_objects() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let keep = KnowledgeId::new();
        let ghost = KnowledgeId::new();
        for (id, name) in [(&keep, "保留概念新路径"), (&ghost, "新路径将被删除的概念")]
        {
            CanonicalEngine::new(&mut store)
                .publish(
                    id.clone(),
                    CanonicalPayload::Concept {
                        name: name.into(),
                        aliases: vec![],
                        summary: format!("{name} 的足够长摘要内容超过二十字。"),
                    },
                    None,
                    CommandControl::new("test", "publish", name),
                )
                .unwrap();
        }
        // 第一次查询（生成 chain，文档缓存建立）。
        let spec = gswiki_domain::QuerySpec::for_text("概念新路径", 10);
        {
            let mut service = SearchService::new(&mut store);
            let _ = service.search(spec.clone()).unwrap();
        }
        // 物理删除 ghost（索引不重建、文档缓存陈旧）。
        store
            .connection()
            .execute_batch("PRAGMA foreign_keys=OFF")
            .unwrap();
        store
            .connection()
            .execute(
                "DELETE FROM knowledge_object WHERE knowledge_id=?1",
                [ghost.as_str()],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "DELETE FROM canonical_search_document WHERE knowledge_id=?1",
                [ghost.as_str()],
            )
            .unwrap();
        // 换一个查询（走 generate_chain 新生成路径而非 chain 缓存）。
        let spec2 = gswiki_domain::QuerySpec::for_text("概念新路径 另一个查询词", 10);
        let second = {
            let mut service = SearchService::new(&mut store);
            service.search(spec2).unwrap()
        };
        assert!(
            second
                .slice
                .items
                .iter()
                .all(|item| item.knowledge_id != ghost),
            "generate_chain 新生成路径也不得返回幽灵对象"
        );
    }
}

#[cfg(test)]
mod ghost_filter_tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    #[test]
    fn cached_chain_filters_physically_deleted_objects() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let keep = KnowledgeId::new();
        let ghost = KnowledgeId::new();
        for (id, name) in [(&keep, "保留概念"), (&ghost, "将被删除的概念")] {
            CanonicalEngine::new(&mut store)
                .publish(
                    id.clone(),
                    CanonicalPayload::Concept {
                        name: name.into(),
                        aliases: vec![],
                        summary: format!("{name} 的足够长摘要内容超过二十字。"),
                    },
                    None,
                    CommandControl::new("test", "publish", name),
                )
                .unwrap();
        }
        // 第一次查询生成 chain 缓存（含两个对象）。
        let spec = gswiki_domain::QuerySpec::for_text("概念", 10);
        let first = {
            let mut service = SearchService::new(&mut store);
            service.search(spec.clone()).unwrap()
        };
        assert!(first.slice.items.len() >= 2, "首次查询应含两个对象");

        // 物理删除 ghost（模拟历史遗留的幽灵对象：对象表与投影表均已删除，
        // 但 chain 缓存里仍有它的 id——旧快照仍有效，索引不重放）。
        store
            .connection()
            .execute_batch("PRAGMA foreign_keys=OFF")
            .unwrap();
        store
            .connection()
            .execute(
                "DELETE FROM knowledge_object WHERE knowledge_id=?1",
                [ghost.as_str()],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "DELETE FROM canonical_search_document WHERE knowledge_id=?1",
                [ghost.as_str()],
            )
            .unwrap();

        // 再次同查询（chain 缓存命中）：ghost 必须被当前 projection 过滤。
        let second = {
            let mut service = SearchService::new(&mut store);
            service.search(spec).unwrap()
        };
        assert!(
            second
                .slice
                .items
                .iter()
                .all(|item| item.knowledge_id != ghost),
            "已物理删除的对象不得通过 chain 缓存被注入（幽灵对象过滤）"
        );
        assert!(
            second
                .slice
                .items
                .iter()
                .any(|item| item.knowledge_id == keep),
            "保留对象应正常返回"
        );
    }
}

#[cfg(test)]
mod documents_cache_tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{CanonicalPayload, KnowledgeId};

    #[test]
    fn cache_shares_within_commit_and_reloads_on_new_commit() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let (first, second) = {
            let service = SearchService::new(&mut store);
            (
                service.current_documents(0, 0).unwrap(),
                service.current_documents(0, 0).unwrap(),
            )
        };
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "同 index_commit 的两次加载必须共享 Arc（缓存命中）"
        );

        CanonicalEngine::new(&mut store)
            .publish(
                KnowledgeId::new(),
                CanonicalPayload::Concept {
                    name: "缓存失效验证概念".into(),
                    aliases: vec![],
                    summary: "用于验证 index_commit 变化后文档缓存重载的足够长摘要。".into(),
                },
                None,
                CommandControl::new("test", "publish", "cache-invalidation"),
            )
            .unwrap();
        // publish 改变数据 commit；index_commit 在 process_pending 重放投影后
        // 才前进——缓存 key 用 index_commit 意味着「重放后失效重载」，
        // 与 search 一体先 process_pending 的真实流程一致。
        let _ = crate::outbox::OutboxWorker::new(&store).process_pending();
        let third = {
            let service = SearchService::new(&mut store);
            let index_commit = service.indexed_commit().unwrap().unwrap_or(0);
            let generation =
                crate::retrieval::retrieval_generation(service.store.connection()).unwrap();
            service.current_documents(index_commit, generation).unwrap()
        };
        assert!(
            !std::sync::Arc::ptr_eq(&first, &third),
            "index_commit 变化后必须重新加载而非返回旧缓存"
        );
        assert!(third.values().any(|d| d.title == "缓存失效验证概念"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_matching_respects_word_boundaries() {
        // Substring inside an unrelated word must not count as a title hit.
        assert_eq!(title_match_value("Cartography", "art"), 1.0);
        // Whole-word and prefix matches do.
        assert!(title_match_value("Art", "art") > 1.5);
        assert!(title_match_value("Retrieval architecture", "retriev") > 1.0);
        // CJK has no word spacing, so a character sequence is the match.
        assert!(title_match_value("索引结构设计", "索引结构") > 1.5);
    }

    #[test]
    fn query_planner_splits_long_cjk_and_short_terms() {
        let plan = plan_query("Rust记忆 内存 记忆宫殿检索效率验证");
        assert!(plan.fts_terms.iter().any(|term| term == "rust"));
        assert!(plan.like_terms.iter().any(|term| term == "记忆"));
        assert!(plan.like_terms.iter().any(|term| term == "内存"));
        assert!(plan.fts_terms.iter().any(|term| term == "率验证"));
    }

    #[test]
    fn like_patterns_escape_wildcards() {
        assert_eq!(escape_like("a%b_c\\d"), "a\\%b\\_c\\\\d");
    }

    #[test]
    fn ranker_selection_is_explicit_and_defaults_to_fusion() {
        assert_eq!(Ranker::parse(None), Ranker::Fusion);
        assert_eq!(Ranker::parse(Some("")), Ranker::Fusion);
        assert_eq!(Ranker::parse(Some("rrf")), Ranker::Rrf);
        assert_eq!(Ranker::parse(Some("ACTIVATION")), Ranker::Activation);
        assert_eq!(Ranker::parse(Some("fusion")), Ranker::Fusion);
        // A typo must not silently change what is measured: it falls back to the default.
        assert_eq!(Ranker::parse(Some("rf")), Ranker::Fusion);
    }

    #[test]
    fn fusion_modulation_stays_inside_its_band() {
        // The band is what keeps trust/readability from inverting a large relevance gap.
        assert_eq!(modulation_band(0.2), FUSION_FLOOR);
        assert_eq!(modulation_band(1.8), FUSION_CEIL);
        assert_eq!(modulation_band(1.0), 1.0);
    }

    #[test]
    fn activation_uses_the_exact_request_ranked_at() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let t30 = chrono::DateTime::parse_from_rfc3339("2026-01-31T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let knowledge_id = KnowledgeId::from_value("kno_activation_clock").unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO canonical_access_stat(knowledge_id,access_count,last_accessed_at)
                 VALUES (?1,0,?2)",
                params![knowledge_id.as_str(), t0.to_rfc3339()],
            )
            .unwrap();
        let candidate = FusedCandidate {
            knowledge_id,
            revision_id: RevisionId::from_value("rev_activation_clock").unwrap(),
            score: 0.1,
            relevance: 0.1,
            direct_relevance: 0.1,
            match_routes: vec!["fts5".into()],
            occurrence_ids: vec![],
        };
        let query = QuerySpec::for_text("activation", 1);
        let adjustments = std::collections::HashMap::new();

        let first = rerank_with_dimensions_at(
            &store,
            vec![candidate.clone()],
            &query,
            &adjustments,
            true,
            t0,
        )
        .unwrap();
        let later =
            rerank_with_dimensions_at(&store, vec![candidate], &query, &adjustments, true, t30)
                .unwrap();

        assert_eq!(first.len(), 1);
        assert_eq!(later.len(), 1);
        let ratio = later[0].score / first[0].score;
        assert!(
            (ratio - 0.5).abs() < 1e-12,
            "exact ranked_at ratio: {ratio}"
        );
    }

    #[test]
    fn activation_uses_v4_at_g0_without_adding_clock_to_other_rankers() {
        let static_hash = ContentHash::from_bytes(b"fixed activation request");
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let t1 = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:01Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let first = ChainIdentity::new(
            static_hash.clone(),
            None,
            0,
            0,
            Ranker::Activation,
            Some(t0),
        )
        .unwrap();
        let later = ChainIdentity::new(
            static_hash.clone(),
            None,
            0,
            0,
            Ranker::Activation,
            Some(t1),
        )
        .unwrap();
        let fusion =
            ChainIdentity::new(static_hash.clone(), None, 0, 0, Ranker::Fusion, None).unwrap();
        let rrf = ChainIdentity::new(static_hash, None, 0, 0, Ranker::Rrf, None).unwrap();

        assert_eq!(first.format_version, Some(GENERATION_CHAIN_FORMAT_VERSION));
        assert_eq!(first.ranked_at, Some(t0));
        assert_eq!(later.ranked_at, Some(t1));
        assert_ne!(first.chain_key, later.chain_key);
        assert_eq!(first.request_hash, fusion.request_hash);
        assert_eq!(fusion.format_version, None);
        assert_eq!(fusion.chain_key, None);
        assert_eq!(fusion.ranked_at, None);
        assert_eq!(rrf.format_version, fusion.format_version);
        assert_eq!(rrf.chain_key, fusion.chain_key);
        assert_eq!(rrf.ranked_at, None);
    }

    #[test]
    fn the_ranker_and_embedder_are_part_of_the_query_hash() {
        let query = QuerySpec::for_text("ranked query", 5);
        let rrf = query_hash(&query, Ranker::Rrf, None).unwrap();
        let activation = query_hash(&query, Ranker::Activation, None).unwrap();
        let fusion = query_hash(&query, Ranker::Fusion, None).unwrap();
        // Without this the A/B comparison would read the first ranker's cached chain twice.
        assert_ne!(rrf, activation);
        assert_ne!(rrf, fusion);
        assert_ne!(
            query_hash(&query, Ranker::Fusion, Some("model-a:1024")).unwrap(),
            query_hash(&query, Ranker::Fusion, Some("model-b:768")).unwrap()
        );
    }
}

#[cfg(test)]
mod scoped_graph_tests {
    use super::*;
    use crate::{CanonicalEngine, CommandControl};
    use gswiki_domain::{
        AssertionForm, AssertionPayload, CanonicalPayload, ParticipantTarget, RelationPayload,
        RoleParticipant, ValidInterval,
    };

    fn publish_concept(store: &mut Store, id: &str, name: &str) -> (KnowledgeId, RevisionId) {
        let id = KnowledgeId::from_value(id).unwrap();
        let receipt = CanonicalEngine::new(store)
            .publish(
                id.clone(),
                CanonicalPayload::Concept {
                    name: name.into(),
                    aliases: vec![],
                    summary: "scoped graph limit fixture".into(),
                },
                None,
                CommandControl::new("scoped-graph-limit", "publish", id.as_str()),
            )
            .unwrap();
        (id, receipt.head_revisions[0].revision_id.clone())
    }

    fn publish_relation(store: &mut Store, source: &KnowledgeId, target: &KnowledgeId) {
        CanonicalEngine::new(store)
            .publish(
                KnowledgeId::new(),
                CanonicalPayload::Assertion(AssertionPayload {
                    form: AssertionForm::Relation,
                    claim_text: None,
                    relation: Some(RelationPayload {
                        predicate_id: "depends_on".into(),
                        participants: vec![
                            RoleParticipant {
                                role_id: "source".into(),
                                ordinal: 0,
                                target: ParticipantTarget::Knowledge {
                                    id: source.clone(),
                                    basis_revision: None,
                                },
                            },
                            RoleParticipant {
                                role_id: "dependency".into(),
                                ordinal: 1,
                                target: ParticipantTarget::Knowledge {
                                    id: target.clone(),
                                    basis_revision: None,
                                },
                            },
                        ],
                        strength: None,
                        distribution: None,
                    }),
                    valid: ValidInterval::unknown(),
                }),
                None,
                CommandControl::new(
                    "scoped-graph-limit",
                    "relation",
                    &format!("relation-{}", target.as_str()),
                ),
            )
            .unwrap();
    }

    #[test]
    fn retired_graph_targets_are_filtered_before_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let (root, root_revision) = publish_concept(&mut store, "kno_limit_root", "Limit Root");
        let (retired, _) = publish_concept(&mut store, "kno_limit_a_retired", "Limit Retired");
        let (allowed, _) = publish_concept(&mut store, "kno_limit_z_active", "Limit Active");
        publish_relation(&mut store, &root, &retired);
        publish_relation(&mut store, &root, &allowed);
        let scope = MemoryScope::harness("limit").unwrap();
        store.connection().execute(
            "INSERT INTO canonical_memory_access_state(
                knowledge_id,scope_type,scope_id,recall_status,created_at,updated_at
             ) VALUES (?1,'harness','limit','retired','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            [retired.as_str()],
        ).unwrap();
        let mut batch = CandidateBatch {
            operation_id: OperationId::new(),
            stage: "recall".into(),
            index_revision: "test".into(),
            records: vec![candidate_record(
                "exact:root".into(),
                root.as_str(),
                root_revision.as_str(),
                "exact",
                0.95,
                0,
            )
            .unwrap()],
        };

        SearchService::new(&mut store)
            .with_memory_scope(scope)
            .unwrap()
            .graph_expand_with_limit(&mut batch, 1, &[], 1)
            .unwrap();

        assert!(batch
            .records
            .iter()
            .any(|record| record.knowledge_id == allowed));
        assert!(!batch
            .records
            .iter()
            .any(|record| record.knowledge_id == retired));
    }
}
