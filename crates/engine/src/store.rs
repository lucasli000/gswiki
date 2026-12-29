use crate::{EngineError, Result};
use gswiki_domain::{ArtifactRef, AuditManifest, OperationId};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// Monotonic counter of memory-affecting writes.
///
/// A retrieved result is only valid for the content it was computed against: once
/// something is captured, published or promoted, the next lookup must see it. A
/// cache that survives its own write turns "learn, then recall" into "learn, then
/// recall nothing new" for the length of its TTL — which silently breaks the whole
/// learning loop. The generation lets a cache key include "what the store looked
/// like" without versioning every object: any write misses every stale lookup.
static WRITE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Record that memory-affecting content changed.
pub fn note_write() {
    WRITE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Current write generation, used to scope retrieval caches.
pub fn write_generation() -> u64 {
    WRITE_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS legacy_records (
    importer TEXT NOT NULL,
    external_id TEXT NOT NULL,
    legacy_kind TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    normalization_status TEXT NOT NULL,
    status_reason TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (importer, external_id)
);
CREATE TABLE IF NOT EXISTS legacy_relations (
    importer TEXT NOT NULL,
    external_id TEXT NOT NULL,
    relation_family TEXT NOT NULL,
    src TEXT,
    dst TEXT,
    predicate TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    normalization_status TEXT NOT NULL,
    status_reason TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (importer, external_id)
);
CREATE TABLE IF NOT EXISTS legacy_node_map (
    importer TEXT NOT NULL,
    external_id TEXT NOT NULL,
    knowledge_id TEXT,
    normalization_status TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (importer, external_id)
);
CREATE TABLE IF NOT EXISTS audit_operations (
    operation_id TEXT PRIMARY KEY,
    audit_id TEXT NOT NULL UNIQUE,
    snapshot_id TEXT NOT NULL,
    status_json TEXT NOT NULL,
    coverage_json TEXT NOT NULL,
    manifest_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS audit_artifacts (
    operation_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    hash TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    media_type TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (operation_id, kind, artifact_id),
    FOREIGN KEY (operation_id) REFERENCES audit_operations(operation_id)
);
CREATE TABLE IF NOT EXISTS outbox (
    event_id TEXT PRIMARY KEY,
    operation_id TEXT,
    event_kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    processed_at TEXT,
    -- At-least-once delivery: a failed event keeps its error and is retried with
    -- backoff; after MAX attempts it is parked as dead instead of disappearing.
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    next_retry_at TEXT,
    dead_at TEXT,
    -- Denormalised for the watermark: scanning json_extract over a large backlog made
    -- every search do a full table scan.
    commit_seq INTEGER
);
CREATE TABLE IF NOT EXISTS knowledge_object (
    knowledge_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    assertion_form TEXT,
    state TEXT NOT NULL,
    head_revision TEXT,
    revision_no INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (kind IN ('concept','topic','assertion','procedure','policy','episode','failure_pattern','inquiry')),
    CHECK (state IN ('active','draining','merged','split','retracted','deprecated','navigation_hidden'))
);
CREATE TABLE IF NOT EXISTS knowledge_revision (
    revision_id TEXT PRIMARY KEY,
    knowledge_id TEXT NOT NULL,
    revision_no INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    recorded_from TEXT NOT NULL,
    recorded_to TEXT,
    origin_trust TEXT NOT NULL DEFAULT 'model_derived_reviewed' CHECK (origin_trust IN ('human_asserted','system_verified','model_derived_reviewed','external_untrusted')),
    UNIQUE (knowledge_id, revision_no),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE TRIGGER IF NOT EXISTS knowledge_revision_origin_trust_immutable
BEFORE UPDATE OF origin_trust ON knowledge_revision
WHEN NEW.origin_trust <> OLD.origin_trust
BEGIN SELECT RAISE(ABORT, 'origin_trust is immutable'); END;
CREATE UNIQUE INDEX IF NOT EXISTS one_open_revision
ON knowledge_revision(knowledge_id) WHERE recorded_to IS NULL;
CREATE TRIGGER IF NOT EXISTS knowledge_revision_immutable_update
BEFORE UPDATE ON knowledge_revision
WHEN OLD.knowledge_id != NEW.knowledge_id
  OR OLD.revision_no != NEW.revision_no
  OR OLD.payload_json != NEW.payload_json
  OR OLD.content_hash != NEW.content_hash
  OR OLD.recorded_from != NEW.recorded_from
BEGIN SELECT RAISE(ABORT, 'immutable_revision'); END;
CREATE TRIGGER IF NOT EXISTS knowledge_revision_immutable_delete
BEFORE DELETE ON knowledge_revision
BEGIN SELECT RAISE(ABORT, 'immutable_revision'); END;
CREATE TABLE IF NOT EXISTS relation_participant (
    revision_id TEXT NOT NULL,
    role_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    target_id TEXT,
    basis_revision TEXT,
    literal_value TEXT,
    literal_unit TEXT,
    PRIMARY KEY (revision_id, role_id, ordinal),
    FOREIGN KEY (revision_id) REFERENCES knowledge_revision(revision_id),
    FOREIGN KEY (target_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE INDEX IF NOT EXISTS relation_participant_target
ON relation_participant(target_id) WHERE target_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS topic_parent (
    edge_id TEXT PRIMARY KEY,
    parent_topic TEXT NOT NULL,
    child_topic TEXT NOT NULL,
    recorded_from TEXT NOT NULL,
    recorded_to TEXT,
    FOREIGN KEY (parent_topic) REFERENCES knowledge_object(knowledge_id),
    FOREIGN KEY (child_topic) REFERENCES knowledge_object(knowledge_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS one_active_topic_parent
ON topic_parent(parent_topic, child_topic) WHERE recorded_to IS NULL;
CREATE TABLE IF NOT EXISTS topic_member (
    edge_id TEXT PRIMARY KEY,
    topic TEXT NOT NULL,
    target_id TEXT NOT NULL,
    recorded_from TEXT NOT NULL,
    recorded_to TEXT,
    FOREIGN KEY (topic) REFERENCES knowledge_object(knowledge_id),
    FOREIGN KEY (target_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS one_active_topic_member
ON topic_member(topic, target_id) WHERE recorded_to IS NULL;
CREATE TABLE IF NOT EXISTS identity_redirect (
    source_id TEXT PRIMARY KEY,
    target_id TEXT NOT NULL,
    changeset_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY (source_id) REFERENCES knowledge_object(knowledge_id),
    FOREIGN KEY (target_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE TABLE IF NOT EXISTS split_map (
    original_id TEXT NOT NULL,
    child_id TEXT NOT NULL,
    changeset_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (original_id, child_id),
    FOREIGN KEY (original_id) REFERENCES knowledge_object(knowledge_id),
    FOREIGN KEY (child_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE TABLE IF NOT EXISTS cleaning_changeset (
    changeset_id TEXT PRIMARY KEY,
    idempotency_key TEXT UNIQUE,
    operation TEXT NOT NULL,
    actor TEXT NOT NULL,
    reason TEXT NOT NULL,
    request_hash TEXT NOT NULL,
    result_json TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS canonical_commit (
    commit_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    changeset_id TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL,
    FOREIGN KEY (changeset_id) REFERENCES cleaning_changeset(changeset_id)
);
CREATE TABLE IF NOT EXISTS canonical_source (
    source_id TEXT PRIMARY KEY,
    connector TEXT NOT NULL,
    external_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (connector, external_id)
);
CREATE TABLE IF NOT EXISTS canonical_source_revision (
    source_revision_id TEXT PRIMARY KEY,
    source_id TEXT NOT NULL,
    external_version TEXT,
    content_hash TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    FOREIGN KEY (source_id) REFERENCES canonical_source(source_id)
);
CREATE TABLE IF NOT EXISTS canonical_evidence (
    evidence_id TEXT PRIMARY KEY,
    source_revision_id TEXT NOT NULL,
    locator TEXT NOT NULL,
    excerpt TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    superseded_by TEXT,
    FOREIGN KEY (source_revision_id) REFERENCES canonical_source_revision(source_revision_id)
);
CREATE TABLE IF NOT EXISTS canonical_evidence_link (
    evidence_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    subject_revision TEXT NOT NULL,
    effect TEXT NOT NULL,
    PRIMARY KEY (evidence_id, subject_revision, effect),
    FOREIGN KEY (evidence_id) REFERENCES canonical_evidence(evidence_id),
    FOREIGN KEY (subject_revision) REFERENCES knowledge_revision(revision_id)
);
CREATE TABLE IF NOT EXISTS assertion_assessment (
    assessment_id TEXT PRIMARY KEY,
    assertion_revision TEXT NOT NULL,
    assessor TEXT NOT NULL,
    method TEXT NOT NULL,
    method_version TEXT NOT NULL,
    confidence REAL,
    created_at TEXT NOT NULL,
    CHECK (confidence IS NULL OR (confidence >= 0 AND confidence <= 1)),
    FOREIGN KEY (assertion_revision) REFERENCES knowledge_revision(revision_id)
);
CREATE TABLE IF NOT EXISTS canonical_snapshot (
    snapshot_id TEXT PRIMARY KEY,
    commit_seq INTEGER NOT NULL,
    index_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (commit_seq, index_commit_seq)
);
CREATE TABLE IF NOT EXISTS canonical_search_document (
    knowledge_id TEXT PRIMARY KEY,
    revision_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    search_text TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS canonical_search_fts USING fts5(
    content,
    knowledge_id UNINDEXED,
    revision_id UNINDEXED,
    tokenize='trigram'
);
CREATE TABLE IF NOT EXISTS canonical_search_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS canonical_search_vector (
    knowledge_id TEXT PRIMARY KEY,
    revision_id TEXT NOT NULL,
    model TEXT NOT NULL,
    dim INTEGER NOT NULL,
    embedding BLOB NOT NULL,
    content_hash TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS canonical_search_chain (
    snapshot_id TEXT NOT NULL,
    query_hash TEXT NOT NULL,
    original_operation_id TEXT NOT NULL,
    chain_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, query_hash)
);
-- Durable recall identity and full chain. The short-lived search_chain cache is
-- only an optimisation; decision cursors and feedback attribution use this row.
CREATE TABLE IF NOT EXISTS canonical_recall_decision (
    decision_id TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL,
    query_hash TEXT NOT NULL,
    original_operation_id TEXT NOT NULL,
    fusion_root_json TEXT NOT NULL,
    chain_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS recall_decision_chain_key
ON canonical_recall_decision(snapshot_id,query_hash);
INSERT OR IGNORE INTO canonical_search_meta(key,value) VALUES('rank_state_epoch','0');
INSERT OR IGNORE INTO canonical_search_meta(key,value) VALUES('retrieval_generation','0');
CREATE TABLE IF NOT EXISTS canonical_search_run (
    operation_id TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL,
    query_hash TEXT NOT NULL,
    query_json TEXT NOT NULL,
    slice_json TEXT NOT NULL,
    trace_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY (operation_id) REFERENCES audit_operations(operation_id)
);
CREATE TABLE IF NOT EXISTS canonical_memory_state (
    knowledge_id TEXT PRIMARY KEY,
    ease REAL NOT NULL DEFAULT 2.5,
    interval_days INTEGER NOT NULL DEFAULT 0,
    repetitions INTEGER NOT NULL DEFAULT 0,
    due_at TEXT NOT NULL,
    last_reviewed_at TEXT,
    last_quality INTEGER,
    importance REAL NOT NULL DEFAULT 0.5,
    review_count INTEGER NOT NULL DEFAULT 0,
    access_count INTEGER NOT NULL DEFAULT 0,
    last_accessed_at TEXT,
    last_harness_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (ease >= 1.3),
    CHECK (last_quality IS NULL OR (last_quality >= 0 AND last_quality <= 5)),
    CHECK (importance >= 0 AND importance <= 1),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE TABLE IF NOT EXISTS canonical_memory_event (
    event_id TEXT PRIMARY KEY,
    knowledge_id TEXT NOT NULL,
    harness_id TEXT NOT NULL,
    quality INTEGER NOT NULL,
    previous_ease REAL NOT NULL,
    next_ease REAL NOT NULL,
    previous_interval_days INTEGER NOT NULL,
    next_interval_days INTEGER NOT NULL,
    reviewed_at TEXT NOT NULL,
    CHECK (quality >= 0 AND quality <= 5),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE INDEX IF NOT EXISTS memory_legacy_review_watermark
ON canonical_memory_event(knowledge_id,reviewed_at,event_id);
-- Unified memory facts. The legacy table above remains review-specific and is
-- still written for old readers; this log permits non-review events and keeps
-- pre-Canonical observations free of fabricated knowledge/revision identifiers.
CREATE TABLE IF NOT EXISTS canonical_memory_event_log (
    event_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    event_kind TEXT NOT NULL CHECK (event_kind IN (
        'observed','exposed','opened','applied','reviewed','consolidated',
        'invalidated','retired','merged','restored'
    )),
    knowledge_id TEXT,
    revision_id TEXT,
    capture_id TEXT,
    occurred_at TEXT,
    recorded_at TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    decision_id TEXT,
    payload_json TEXT NOT NULL DEFAULT '{}',
    request_hash TEXT NOT NULL,
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0)),
    CHECK (event_kind = 'observed' OR knowledge_id IS NOT NULL),
    CHECK (event_kind = 'observed' OR revision_id IS NOT NULL
        OR COALESCE(json_extract(payload_json,'$.legacy'),0) = 1)
);
CREATE INDEX IF NOT EXISTS memory_event_object_scope
ON canonical_memory_event_log(knowledge_id,scope_type,scope_id,event_seq);
CREATE INDEX IF NOT EXISTS memory_event_decision
ON canonical_memory_event_log(decision_id) WHERE decision_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS memory_event_capture
ON canonical_memory_event_log(capture_id,event_kind) WHERE capture_id IS NOT NULL;

-- Scoped review is deliberately not backfilled from the global SM2 row: the
-- old table cannot tell which harness produced its aggregate counters.
CREATE TABLE IF NOT EXISTS canonical_memory_review_state_v2 (
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    ease REAL NOT NULL DEFAULT 2.5,
    interval_days INTEGER NOT NULL DEFAULT 0,
    repetitions INTEGER NOT NULL DEFAULT 0,
    due_at TEXT NOT NULL,
    last_reviewed_at TEXT,
    last_quality INTEGER,
    importance REAL NOT NULL DEFAULT 0.5,
    review_count INTEGER NOT NULL DEFAULT 0,
    review_status TEXT NOT NULL DEFAULT 'scheduled'
        CHECK (review_status IN ('scheduled','retired')),
    last_event_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (knowledge_id,scope_type,scope_id),
    CHECK (ease >= 1.3),
    CHECK (last_quality IS NULL OR (last_quality >= 0 AND last_quality <= 5)),
    CHECK (importance >= 0 AND importance <= 1),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0)),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE INDEX IF NOT EXISTS memory_review_scoped_due
ON canonical_memory_review_state_v2(scope_type,scope_id,review_status,due_at);

-- O(1) max(occurred_seconds,occurred_nanos,event_order) per independent review
-- projection. Scoped order is event_log.event_seq; legacy order is its rowid.
CREATE TABLE IF NOT EXISTS canonical_memory_review_watermark (
    projection TEXT NOT NULL CHECK (projection IN ('legacy','scoped')),
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    occurred_seconds INTEGER NOT NULL,
    occurred_nanos INTEGER NOT NULL,
    event_order INTEGER NOT NULL,
    PRIMARY KEY (projection,knowledge_id,scope_type,scope_id),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0))
);

-- Scoped access is independent of review state. Legacy record_access counters
-- are never copied into this projection or treated as opened/applied evidence.
CREATE TABLE IF NOT EXISTS canonical_memory_access_state (
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    recall_status TEXT NOT NULL DEFAULT 'active'
        CHECK (recall_status IN ('active','cooling','dormant','retired')),
    exposed_count INTEGER NOT NULL DEFAULT 0,
    opened_count INTEGER NOT NULL DEFAULT 0,
    applied_count INTEGER NOT NULL DEFAULT 0,
    last_exposed_at TEXT,
    last_opened_at TEXT,
    last_applied_at TEXT,
    last_event_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (knowledge_id,scope_type,scope_id),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0)),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE TABLE IF NOT EXISTS canonical_workshop_proposal (
    proposal_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('relation','merge','prune','summary')),
    dataset_split TEXT NOT NULL CHECK(dataset_split IN ('train','validation','test')),
    fingerprint TEXT NOT NULL UNIQUE,
    model TEXT NOT NULL,
    actor TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    evidence_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('proposed','needs_evidence','rejected','applied')),
    validation_json TEXT NOT NULL,
    result_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS workshop_proposal_status
ON canonical_workshop_proposal(status,kind,created_at);
CREATE TABLE IF NOT EXISTS canonical_legacy_link (
    importer TEXT NOT NULL,
    external_id TEXT NOT NULL,
    link_kind TEXT NOT NULL CHECK(link_kind IN ('node','relation')),
    knowledge_id TEXT NOT NULL,
    revision_id TEXT NOT NULL,
    source_content_hash TEXT NOT NULL,
    evidence_id TEXT NOT NULL,
    promoted_at TEXT NOT NULL,
    PRIMARY KEY (importer,external_id,link_kind)
);
CREATE INDEX IF NOT EXISTS legacy_link_knowledge
ON canonical_legacy_link(link_kind,knowledge_id);
-- Diagnostics and evidence lookups scan by revision; without this the query plan
-- degrades to a correlated full scan (measured: 8m7s -> 0.8s once indexed).
CREATE INDEX IF NOT EXISTS evidence_link_subject
ON canonical_evidence_link(subject_revision);
CREATE INDEX IF NOT EXISTS evidence_link_subject_id
ON canonical_evidence_link(subject_id);
-- Interference counts duplicate titles for every ranked candidate. Without this index
-- each count was a full scan of 114k assertions: measured 2.23s per call, which is what
-- made a fresh query take 6s.
CREATE INDEX IF NOT EXISTS search_document_kind_title
    ON canonical_search_document(kind, title);
CREATE INDEX IF NOT EXISTS knowledge_object_state_kind
ON knowledge_object(state,kind);
-- Join path for relation participants back to their owning object. Without this
-- the orphan diagnostic scans every active object per outer row (O(n^2)).
CREATE INDEX IF NOT EXISTS knowledge_object_head_revision
ON knowledge_object(head_revision);
CREATE INDEX IF NOT EXISTS memory_state_due
ON canonical_memory_state(due_at);

-- Derived reading projection. Rebuilt from the immutable raw import; never
-- authoritative. Pages group chunks into documents so the reader sees structure.
CREATE TABLE IF NOT EXISTS canonical_document (
    document_id TEXT PRIMARY KEY,
    source_path TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    tags TEXT NOT NULL DEFAULT '',
    section_count INTEGER NOT NULL,
    char_count INTEGER NOT NULL,
    quality TEXT NOT NULL DEFAULT 'ok',
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS canonical_document_section (
    document_id TEXT NOT NULL,
    section_index INTEGER NOT NULL,
    heading TEXT NOT NULL,
    heading_level INTEGER NOT NULL DEFAULT 2,
    content TEXT NOT NULL,
    knowledge_id TEXT,
    PRIMARY KEY (document_id, section_index),
    FOREIGN KEY (document_id) REFERENCES canonical_document(document_id)
);
CREATE INDEX IF NOT EXISTS document_section_knowledge
ON canonical_document_section(knowledge_id);
CREATE INDEX IF NOT EXISTS document_title
ON canonical_document(title);
-- Fast write-back staging. Captures are cheap and immediate; consolidation
-- promotes corroborated ones into Canonical. Canonical remains the authority.
CREATE TABLE IF NOT EXISTS canonical_capture (
    capture_id TEXT PRIMARY KEY,
    harness_id TEXT NOT NULL,
    session_id TEXT,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    normalized TEXT NOT NULL,
    subject TEXT,
    tags TEXT NOT NULL DEFAULT '',
    source_ref TEXT,
    confidence REAL NOT NULL DEFAULT 0.6,
    status TEXT NOT NULL DEFAULT 'pending',
    corroborations INTEGER NOT NULL DEFAULT 1,
    knowledge_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (confidence >= 0 AND confidence <= 1),
    CHECK (status IN ('pending','promoted','merged','rejected','expired')),
    CHECK (kind IN ('preference','decision','gotcha','fact','reference'))
);
CREATE UNIQUE INDEX IF NOT EXISTS capture_dedupe
ON canonical_capture(harness_id,kind,normalized) WHERE status IN ('pending','promoted');
CREATE INDEX IF NOT EXISTS capture_status
ON canonical_capture(status,created_at);
CREATE INDEX IF NOT EXISTS capture_harness
ON canonical_capture(harness_id,created_at);
-- User feedback from harnesses and the web UI. Kept as first-class rows so a
-- reported problem survives the process that heard it.
CREATE TABLE IF NOT EXISTS canonical_feedback (
    feedback_id TEXT PRIMARY KEY,
    harness_id TEXT NOT NULL DEFAULT 'unknown',
    feedback_type TEXT NOT NULL DEFAULT 'general',
    rating INTEGER NOT NULL DEFAULT 0,
    content TEXT NOT NULL DEFAULT '',
    source_ref TEXT,
    status TEXT NOT NULL DEFAULT 'open',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS feedback_created
ON canonical_feedback(created_at);
CREATE INDEX IF NOT EXISTS feedback_status
ON canonical_feedback(status,created_at);
-- Dimensions that the source carries but the graph used to drop. Kept separate
-- from payloads because they are derived and rebuildable, and because payloads
-- are immutable per revision while signals can be recomputed.
CREATE TABLE IF NOT EXISTS canonical_signal (
    knowledge_id TEXT PRIMARY KEY,
    revision_id TEXT NOT NULL,
    authority TEXT NOT NULL DEFAULT 'unknown',
    confidence REAL NOT NULL DEFAULT 0.5,
    relation_class TEXT NOT NULL DEFAULT 'semantic',
    recorded_from TEXT,
    recorded_to TEXT,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE INDEX IF NOT EXISTS signal_authority ON canonical_signal(authority);
CREATE INDEX IF NOT EXISTS signal_class ON canonical_signal(relation_class);
CREATE INDEX IF NOT EXISTS signal_recorded_from ON canonical_signal(recorded_from);
CREATE INDEX IF NOT EXISTS signal_confidence ON canonical_signal(confidence);
-- Heading depth was dropped at projection time, so every section looked like a
-- top-level chapter in the outline. Backfill existing databases.
-- Media assets are content-addressed on disk; only metadata and references live
-- here so the database stays small and backups stay usable.
CREATE TABLE IF NOT EXISTS canonical_asset (
    asset_id TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    mime TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    width INTEGER,
    height INTEGER,
    duration_ms INTEGER,
    page_count INTEGER,
    source_path TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS asset_kind ON canonical_asset(kind, created_at);
CREATE TABLE IF NOT EXISTS canonical_asset_text (
    asset_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (asset_id, kind),
    FOREIGN KEY (asset_id) REFERENCES canonical_asset(asset_id)
);
CREATE TABLE IF NOT EXISTS canonical_attachment (
    document_id TEXT NOT NULL,
    section_index INTEGER NOT NULL,
    asset_id TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'inline',
    created_at TEXT NOT NULL,
    PRIMARY KEY (document_id, section_index, asset_id),
    FOREIGN KEY (asset_id) REFERENCES canonical_asset(asset_id)
);
CREATE INDEX IF NOT EXISTS attachment_document ON canonical_attachment(document_id);
-- One embedding per knowledge object. `unit_kind` records what text produced
-- it so a backfill can prioritise and a reader can tell a section vector from a
-- concept vector.
CREATE TABLE IF NOT EXISTS canonical_vector_unit (
    knowledge_id TEXT PRIMARY KEY,
    revision_id TEXT NOT NULL,
    unit_kind TEXT NOT NULL,
    text TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS vector_unit_kind ON canonical_vector_unit(unit_kind);

-- Agent runs: every LLM-driven knowledge task is a row, so cost and outcome are
-- attributable and a crashed run can be resumed.
-- Durable background jobs: the request enqueues, the worker claims with a CAS update,
-- and the client polls. A crashed service leaves "running" rows that startup recovery
-- marks failed instead of leaving phantom work.
CREATE TABLE IF NOT EXISTS canonical_job (
    job_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','running','succeeded','failed','cancelled')),
    owner TEXT NOT NULL,
    params_json TEXT NOT NULL,
    result_json TEXT,
    error TEXT,
    progress TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    cancel_requested INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT
);
CREATE INDEX IF NOT EXISTS job_state ON canonical_job(state, created_at);

CREATE TABLE IF NOT EXISTS canonical_agent_run (
    run_id TEXT PRIMARY KEY,
    task TEXT NOT NULL,
    state TEXT NOT NULL,
    budget_calls INTEGER NOT NULL DEFAULT 0,
    budget_tokens INTEGER NOT NULL DEFAULT 0,
    calls_used INTEGER NOT NULL DEFAULT 0,
    tokens_used INTEGER NOT NULL DEFAULT 0,
    proposals_created INTEGER NOT NULL DEFAULT 0,
    proposals_rejected INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    started_at TEXT NOT NULL,
    finished_at TEXT
);
CREATE INDEX IF NOT EXISTS agent_run_state ON canonical_agent_run(state, started_at);

CREATE TABLE IF NOT EXISTS canonical_agent_step (
    run_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    prompt_digest TEXT,
    tokens_used INTEGER NOT NULL DEFAULT 0,
    output_digest TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

-- Labelled queries for measuring retrieval. Without this set every ranking
-- change is unverifiable.
CREATE TABLE IF NOT EXISTS canonical_eval_query (
    query_id TEXT PRIMARY KEY,
    query TEXT NOT NULL,
    expected_ids TEXT NOT NULL,
    split TEXT NOT NULL DEFAULT 'train',
    note TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS eval_split ON canonical_eval_query(split);

CREATE TABLE IF NOT EXISTS canonical_eval_run (
    run_id TEXT PRIMARY KEY,
    variant TEXT NOT NULL,
    queries INTEGER NOT NULL,
    recall_at_5 REAL NOT NULL,
    recall_at_10 REAL NOT NULL,
    mrr REAL NOT NULL,
    ndcg_at_10 REAL NOT NULL,
    detail_json TEXT,
    created_at TEXT NOT NULL,
    -- Run manifest: a metric is only comparable when the same corpus, index, ranker,
    -- channel and query set produced it.
    split TEXT,
    ranker TEXT,
    channel TEXT,
    corpus_commit INTEGER,
    index_commit INTEGER,
    index_version TEXT,
    eval_set_hash TEXT,
    config_hash TEXT,
    failures INTEGER,
    leak_rate REAL,
    metric_version INTEGER,
    ablation TEXT
);

-- Knowledge domains, multi-label. Method records whether the assignment came
-- from direct document provenance or from neighbour propagation.
CREATE TABLE IF NOT EXISTS canonical_domain (
    knowledge_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    weight REAL NOT NULL DEFAULT 1.0,
    method TEXT NOT NULL DEFAULT 'document',
    updated_at TEXT NOT NULL,
    PRIMARY KEY (knowledge_id, domain)
);
CREATE INDEX IF NOT EXISTS domain_lookup ON canonical_domain(domain);

-- Materialised relation dimensions. Derived from the predicate taxonomy, never
-- authored, so the Canonical graph carries no model-defined schema.
CREATE TABLE IF NOT EXISTS canonical_relation_dim (
    relation_id TEXT PRIMARY KEY,
    predicate TEXT NOT NULL,
    family TEXT NOT NULL,
    types_json TEXT NOT NULL DEFAULT '[]',
    type_count INTEGER NOT NULL DEFAULT 0,
    polarity TEXT NOT NULL,
    symmetry TEXT NOT NULL,
    transitivity TEXT NOT NULL,
    strength TEXT NOT NULL,
    level TEXT NOT NULL,
    modality TEXT NOT NULL,
    subject_id TEXT,
    object_id TEXT,
    subject_domain TEXT,
    object_domain TEXT,
    cross_domain INTEGER NOT NULL DEFAULT 0,
    chainable INTEGER NOT NULL DEFAULT 0,
    computed_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS relation_dim_subject ON canonical_relation_dim(subject_id, chainable);
CREATE INDEX IF NOT EXISTS relation_dim_object ON canonical_relation_dim(object_id, chainable);
CREATE INDEX IF NOT EXISTS relation_dim_family ON canonical_relation_dim(family);

-- Per-claim integrity. Correctness is a relational property: support needs
-- independent sources, usability needs the absence of conflicts, and currency
-- needs a validity window. Materialised so search can decorate results without
-- re-aggregating evidence.
CREATE TABLE IF NOT EXISTS canonical_claim_state (
    knowledge_id TEXT PRIMARY KEY,
    grounding TEXT NOT NULL,
    evidence_count INTEGER NOT NULL DEFAULT 0,
    independent_sources INTEGER NOT NULL DEFAULT 0,
    source_ids TEXT NOT NULL DEFAULT '[]',
    conflict_state TEXT NOT NULL DEFAULT 'clear',
    conflict_count INTEGER NOT NULL DEFAULT 0,
    superseded_by TEXT,
    valid_from TEXT,
    valid_to TEXT,
    usability REAL NOT NULL DEFAULT 0.5,
    reasons TEXT NOT NULL DEFAULT '[]',
    computed_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS claim_state_grounding ON canonical_claim_state(grounding);
CREATE INDEX IF NOT EXISTS claim_state_conflict ON canonical_claim_state(conflict_state)
    WHERE conflict_state <> 'clear';

-- Skill catalogue. Skills are procedural knowledge and deliberately live outside
-- knowledge_object: their bodies must never surface in knowledge retrieval.
CREATE TABLE IF NOT EXISTS canonical_skill (
    skill_id TEXT PRIMARY KEY,
    -- SKILL.md is a cross-harness format: the same name can exist in DSH and in
    -- Claude Code with different content. Identity is (harness, name), not name.
    harness_id TEXT NOT NULL DEFAULT 'dsh',
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL,
    body_hash TEXT NOT NULL,
    body_chars INTEGER NOT NULL DEFAULT 0,
    model_invocable INTEGER NOT NULL DEFAULT 1,
    declared_version TEXT,
    valid_until TEXT,
    reviewed_at TEXT,
    declared_sources TEXT NOT NULL DEFAULT '[]',
    parser_version INTEGER NOT NULL DEFAULT 1,
    imported_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (harness_id, name)
);
CREATE INDEX IF NOT EXISTS skill_model_invocable ON canonical_skill(model_invocable);
CREATE INDEX IF NOT EXISTS skill_harness ON canonical_skill(harness_id);

-- Trigger words are the discovery contract, so ambiguity is measurable.
CREATE TABLE IF NOT EXISTS canonical_skill_trigger (
    trigger TEXT NOT NULL,
    skill_id TEXT NOT NULL,
    PRIMARY KEY (trigger, skill_id)
);
CREATE INDEX IF NOT EXISTS skill_trigger_skill ON canonical_skill_trigger(skill_id);
-- Cross-harness duplicates are a governance signal, so the pair is indexable.

-- References a skill makes to files, other skills or tools. resolved_id is the
-- knowledge object or skill the reference resolved to, when it resolved at all.
CREATE TABLE IF NOT EXISTS canonical_skill_reference (
    skill_id TEXT NOT NULL,
    ref_kind TEXT NOT NULL,
    ref_value TEXT NOT NULL,
    resolved_id TEXT,
    PRIMARY KEY (skill_id, ref_kind, ref_value)
);
CREATE INDEX IF NOT EXISTS skill_reference_resolved ON canonical_skill_reference(resolved_id);

-- Review events. A content change is an implicit review: the body was touched by
-- someone. Explicit declarations are recorded beside them, so the catalogue can
-- distinguish "someone edits this regularly" from "nobody has looked since 2024".
CREATE TABLE IF NOT EXISTS canonical_skill_review (
    skill_id TEXT NOT NULL,
    reviewed_at TEXT NOT NULL,
    source TEXT NOT NULL,
    PRIMARY KEY (skill_id, reviewed_at, source)
);

-- Skill domains. The harness is a domain: it is the boundary within which a
-- procedure is valid, so "which dsh skills cover risk-control" is one query over
-- the same model knowledge already uses.
CREATE TABLE IF NOT EXISTS canonical_skill_domain (
    skill_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    weight REAL NOT NULL DEFAULT 1.0,
    method TEXT NOT NULL DEFAULT 'harness',
    updated_at TEXT NOT NULL,
    PRIMARY KEY (skill_id, domain)
);
CREATE INDEX IF NOT EXISTS skill_domain_lookup ON canonical_skill_domain(domain);

-- Computed governance state, materialised so search can rank by trust.
CREATE TABLE IF NOT EXISTS canonical_skill_state (
    skill_id TEXT PRIMARY KEY,
    state TEXT NOT NULL,
    usability REAL NOT NULL,
    reasons TEXT NOT NULL DEFAULT '[]',
    review_overdue_days INTEGER,
    conflicting_triggers TEXT NOT NULL DEFAULT '[]',
    computed_at TEXT NOT NULL
);

-- Bodies imported from source documents. A claim carries its own text, but the
-- concept minted from the same heading has none; this table is what lets a concept
-- show its section content instead of "no summary".
CREATE TABLE IF NOT EXISTS canonical_imported_section (
    knowledge_id TEXT PRIMARY KEY,
    source_path TEXT NOT NULL,
    heading TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    imported_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS imported_section_heading ON canonical_imported_section(heading);
CREATE UNIQUE INDEX IF NOT EXISTS imported_section_identity
    ON canonical_imported_section(source_path, heading, content_hash);

-- Duplicate adjudication proposals. Cached so a decided pair is never re-sent to the
-- model, and auditable so every verdict shows which model and rationale produced it.
CREATE TABLE IF NOT EXISTS canonical_duplicate_verdict (
    name TEXT NOT NULL,
    left_id TEXT NOT NULL,
    right_id TEXT NOT NULL,
    verdict TEXT NOT NULL,
    rationale TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL,
    decided_at TEXT NOT NULL,
    -- A verdict is about a revision, not only about an id: when either side publishes a
    -- new revision the old judgement no longer applies and must not keep suppressing it.
    left_revision TEXT,
    right_revision TEXT,
    PRIMARY KEY (name, left_id, right_id)
);

-- Long-running commands record an intent before doing external work and are reconciled
-- on startup. This turns "two writes in two transactions" into a crash-safe state
-- machine: a command that committed but did not record its result is finished by the
-- reconciler, not silently diverged.
CREATE TABLE IF NOT EXISTS command_intent (
    command_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','applied','failed')),
    detail_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

-- Aggregated usage history for base-level activation. Aggregated rather than a log:
-- base-level needs a count and a last-seen time, and an unbounded log would grow with
-- every query forever.
CREATE TABLE IF NOT EXISTS canonical_access_stat (
    knowledge_id TEXT PRIMARY KEY,
    access_count INTEGER NOT NULL DEFAULT 0,
    last_accessed_at TEXT NOT NULL
);

-- Filesystem submissions. Distinct from workshop proposals: those are generated from the
-- graph, these arrive as files from a harness and wait for the same human review.
CREATE TABLE IF NOT EXISTS canonical_fs_proposal (
    proposal_id TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    content TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    result_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT,
    UNIQUE (path, content_hash)
);

-- Bearer tokens for remote principals. Only a hash is stored; the plaintext is printed
-- once at creation, so a database leak does not leak credentials.
CREATE TABLE IF NOT EXISTS access_token (
    token_id TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    scopes TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT,
    last_used_at TEXT,
    revoked_at TEXT
);

-- Browser sessions: a token exchanged for a short-lived HttpOnly cookie. Only the
-- sha256 of the session id is stored, and capabilities are resolved from the token on
-- every request (revoking the token kills its sessions).
CREATE TABLE IF NOT EXISTS browser_session (
    id_hash TEXT PRIMARY KEY,
    token_id TEXT NOT NULL,
    csrf_secret TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS browser_session_token ON browser_session(token_id);

-- Derived-state watermarks. Every projection records which canonical commit it has
-- consumed; reads and health can then say "stale by N commits" instead of guessing.
CREATE TABLE IF NOT EXISTS projection_state (
    projection TEXT PRIMARY KEY,
    derived_from_commit INTEGER NOT NULL,
    computed_at TEXT NOT NULL
);

-- C4 final render evidence manifest. Only items actually written by the final
-- formatter are recorded; legacy unscoped operations keep NULL scope columns so
-- they stay distinct from an explicit global scope.
CREATE TABLE IF NOT EXISTS canonical_memory_render_operation (
    operation_id TEXT PRIMARY KEY,
    decision_id TEXT,
    rank_state_epoch INTEGER,
    scope_type TEXT,
    scope_id TEXT,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS canonical_memory_render_item (
    operation_id TEXT NOT NULL,
    knowledge_id TEXT NOT NULL,
    revision_id TEXT NOT NULL,
    PRIMARY KEY(operation_id, knowledge_id)
);

CREATE TABLE IF NOT EXISTS guard_rules (
    rule_id TEXT PRIMARY KEY,
    source_kind TEXT NOT NULL CHECK (source_kind IN ('static_config','policy_object','failure_pattern')),
    origin_trust TEXT NOT NULL CHECK (origin_trust IN ('human_asserted','system_verified','model_derived_reviewed','external_untrusted')),
    tool_pattern TEXT NOT NULL,
    enforcement TEXT NOT NULL CHECK (enforcement IN ('deny','ask','warn')),
    param_conditions_json TEXT NOT NULL DEFAULT '[]',
    window_limit_json TEXT,
    fallback_hint TEXT NOT NULL DEFAULT '',
    priority INTEGER NOT NULL DEFAULT 100,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS guard_rules_enabled_tool ON guard_rules(enabled, tool_pattern);

CREATE TABLE IF NOT EXISTS cognitive_dependencies (
    knowledge_id TEXT NOT NULL,
    dependency_type TEXT NOT NULL CHECK (dependency_type IN ('file_sha256','tool_schema','api_version','config_key')),
    locator TEXT NOT NULL,
    expected_hash TEXT NOT NULL,
    last_checked_hash TEXT,
    is_stale INTEGER NOT NULL DEFAULT 0 CHECK (is_stale IN (0,1)),
    last_checked_at TEXT,
    PRIMARY KEY (knowledge_id, dependency_type, locator),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE INDEX IF NOT EXISTS cognitive_deps_stale ON cognitive_dependencies(is_stale);

CREATE TABLE IF NOT EXISTS cognitive_trajectory_events (
    event_id TEXT PRIMARY KEY,
    session_id TEXT,
    agent_id TEXT,
    scope_type TEXT NOT NULL DEFAULT 'global',
    scope_id TEXT NOT NULL DEFAULT '',
    tool_name TEXT NOT NULL,
    safe_params_json TEXT NOT NULL DEFAULT '{}',
    outcome TEXT NOT NULL,
    error_class TEXT,
    external_verified INTEGER NOT NULL DEFAULT 0 CHECK (external_verified IN (0,1)),
    duration_ms INTEGER,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS traj_created_at ON cognitive_trajectory_events(created_at);

CREATE TABLE IF NOT EXISTS procedure_states (
    procedure_id TEXT NOT NULL,
    revision_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('draft','sandbox_passed','shadow','compiled','degraded','disabled')),
    pass_count INTEGER NOT NULL DEFAULT 0,
    fail_count INTEGER NOT NULL DEFAULT 0,
    shadow_match INTEGER NOT NULL DEFAULT 0,
    shadow_total INTEGER NOT NULL DEFAULT 0,
    code_hash TEXT NOT NULL DEFAULT '',
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (procedure_id, revision_id)
);
CREATE INDEX IF NOT EXISTS procedure_states_state ON procedure_states(state, updated_at);

CREATE TABLE IF NOT EXISTS procedure_cases (
    case_id TEXT PRIMARY KEY,
    procedure_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('train','holdout','edge')),
    input_json TEXT NOT NULL,
    expected_json TEXT,
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1)),
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS procedure_cases_lookup ON procedure_cases(procedure_id, kind, active);

CREATE TABLE IF NOT EXISTS procedure_runs (
    run_id TEXT PRIMARY KEY,
    procedure_id TEXT NOT NULL,
    revision_id TEXT NOT NULL DEFAULT '',
    stage TEXT NOT NULL CHECK (stage IN ('sandbox_test','shadow_compare','invoke')),
    passed INTEGER NOT NULL DEFAULT 0 CHECK (passed IN (0,1)),
    input_json TEXT NOT NULL DEFAULT '{}',
    output_json TEXT,
    error TEXT,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS procedure_runs_proc_time ON procedure_runs(procedure_id, created_at DESC);

CREATE TABLE IF NOT EXISTS immune_events (
    event_id TEXT PRIMARY KEY,
    tool_name TEXT NOT NULL,
    action TEXT NOT NULL,
    rule_ids_json TEXT NOT NULL DEFAULT '[]',
    reason TEXT NOT NULL DEFAULT '',
    fallback_hint TEXT,
    session_id TEXT,
    args_redacted_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    outcome_after TEXT
);
CREATE INDEX IF NOT EXISTS immune_events_time ON immune_events(created_at);

CREATE TABLE IF NOT EXISTS inquiry_queue (
    query_hash TEXT PRIMARY KEY,
    query_text TEXT NOT NULL,
    hit_count INTEGER NOT NULL DEFAULT 1,
    priority REAL NOT NULL DEFAULT 1.0,
    status TEXT NOT NULL CHECK (status IN ('open','researching','resolved','unresolved_no_source')),
    result_knowledge_id TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS inquiry_queue_status_pri ON inquiry_queue(status, priority DESC, updated_at ASC);
"#;

fn ensure_supported_schema_version(version: i64) -> Result<()> {
    if version > SCHEMA_VERSION {
        return Err(EngineError::InvalidState(format!(
            "unsupported schema version {version}: database is newer than supported schema \
             {SCHEMA_VERSION}; upgrade gswiki or restore a matching backup instead of opening it in place"
        )));
    }
    Ok(())
}

/// Schema version written exactly once per upgrade. `PRAGMA user_version` used to live
/// inside SCHEMA and was therefore executed on every open, which took a write lock for a
/// read-only command and made the version a per-open side effect instead of a fact.
const SCHEMA_VERSION: i64 = 39;

/// Add access-tracking columns to databases created before the recall feedback
/// loop existed. SQLite rejects `ADD COLUMN IF NOT EXISTS`, so probe first.
/// Add the heading-level column to databases created before the outline existed.
/// Relation types became multi-label in schema v16. Existing databases need the
/// two new columns; the SCHEMA block only covers fresh ones.
fn migrate_relation_types(db: &Connection) -> Result<()> {
    for (column, definition) in [
        ("types_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("type_count", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let present: bool = db
            .prepare(
                "SELECT COUNT(*) FROM pragma_table_info('canonical_relation_dim') WHERE name=?1",
            )?
            .query_row([column], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)?;
        if !present {
            db.execute_batch(&format!(
                "ALTER TABLE canonical_relation_dim ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    Ok(())
}

/// `canonical_skill` gained parser_version so a smarter extractor re-processes
/// existing rows. The SCHEMA block only covers fresh databases.
/// Review events arrived after the first skill import; existing databases need the
/// table without losing catalogue rows.
/// Filesystem submissions arrived with the write gate.
/// Review landed later: a submitted proposal can be approved or rejected, so the
/// table needs the decision payload and the time it was made.
fn migrate_fs_proposal(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_fs_proposal (
            proposal_id TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            content TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            result_json TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT,
            UNIQUE (path, content_hash)
        );",
    )?;
    for (column, definition) in [("result_json", "TEXT"), ("updated_at", "TEXT")] {
        let present: bool = db
            .prepare(
                "SELECT COUNT(*) FROM pragma_table_info('canonical_fs_proposal') WHERE name=?1",
            )?
            .query_row([column], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)?;
        if !present {
            db.execute_batch(&format!(
                "ALTER TABLE canonical_fs_proposal ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    Ok(())
}

/// Outbox delivery semantics and derived-state watermarks arrived after the first
/// projection layer, so existing databases need the columns and the table.
fn migrate_projection_state(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS projection_state (
            projection TEXT PRIMARY KEY,
            derived_from_commit INTEGER NOT NULL,
            computed_at TEXT NOT NULL
        );",
    )?;
    for (column, definition) in [
        ("attempts", "INTEGER NOT NULL DEFAULT 0"),
        ("last_error", "TEXT"),
        ("next_retry_at", "TEXT"),
        ("dead_at", "TEXT"),
    ] {
        let present: bool = db
            .prepare("SELECT COUNT(*) FROM pragma_table_info('outbox') WHERE name=?1")?
            .query_row([column], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)?;
        if !present {
            db.execute_batch(&format!(
                "ALTER TABLE outbox ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    Ok(())
}

/// Outbox watermarking needs a non-JSON ordering key; a large imported backlog otherwise
/// makes every search scan the whole table.
fn migrate_outbox_commit_seq(db: &Connection) -> Result<()> {
    let present: bool = db
        .prepare("SELECT COUNT(*) FROM pragma_table_info('outbox') WHERE name='commit_seq'")?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !present {
        db.execute_batch("ALTER TABLE outbox ADD COLUMN commit_seq INTEGER;")?;
    }
    db.execute_batch(
        "UPDATE outbox
         SET commit_seq = json_extract(payload_json, '$.commit_seq')
         WHERE commit_seq IS NULL AND json_valid(payload_json);
         CREATE INDEX IF NOT EXISTS outbox_unapplied_seq
            ON outbox(commit_seq) WHERE processed_at IS NULL AND dead_at IS NULL;
         CREATE INDEX IF NOT EXISTS outbox_dead_seq
            ON outbox(commit_seq) WHERE dead_at IS NOT NULL;",
    )?;
    Ok(())
}

/// SQLite cannot ALTER a CHECK constraint; rebuild a table following the official
/// procedure (new table -> copy explicit columns -> count check -> drop -> rename ->
/// restore explicit index/trigger DDL).
///
/// Precondition: called inside the `Store::open` migration transaction where
/// `PRAGMA foreign_keys` was switched OFF before `BEGIN` (and `defer_foreign_keys` is ON),
/// so dropping a parent table referenced by child FKs neither fails nor cascades deletes.
fn rebuild_table_preserving(
    db: &Connection,
    table: &str,
    new_table_ddl: &str,
    columns: &[&str],
) -> Result<()> {
    let before: i64 = db.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
        row.get(0)
    })?;

    let saved_ddl: Vec<String> = {
        let mut statement = db.prepare(
            "SELECT sql FROM sqlite_master
             WHERE tbl_name = ?1 AND type IN ('index','trigger') AND sql IS NOT NULL
             ORDER BY CASE type WHEN 'index' THEN 0 ELSE 1 END, name",
        )?;
        let rows = statement.query_map([table], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    let new_table = format!("{table}_v37_new");
    let col_list = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");

    db.execute_batch(&format!("DROP TABLE IF EXISTS \"{new_table}\";"))?;
    db.execute_batch(new_table_ddl)?;
    db.execute(
        &format!("INSERT INTO \"{new_table}\" ({col_list}) SELECT {col_list} FROM \"{table}\""),
        [],
    )?;

    let after: i64 = db.query_row(
        &format!("SELECT COUNT(*) FROM \"{new_table}\""),
        [],
        |row| row.get(0),
    )?;
    if after != before {
        return Err(EngineError::InvalidState(format!(
            "table {table} rebuild row count mismatch: before={before}, after={after}"
        )));
    }

    db.execute_batch(&format!("DROP TABLE \"{table}\";"))?;
    db.execute_batch(&format!(
        "ALTER TABLE \"{new_table}\" RENAME TO \"{table}\";"
    ))?;
    for ddl in saved_ddl {
        db.execute_batch(&ddl)?;
    }
    Ok(())
}

fn migrate_origin_trust_column(db: &Connection) -> Result<()> {
    let has_column: bool = db
        .prepare(
            "SELECT COUNT(*) FROM pragma_table_info('knowledge_revision') WHERE name='origin_trust'",
        )?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !has_column {
        db.execute_batch(
            "ALTER TABLE knowledge_revision ADD COLUMN origin_trust TEXT NOT NULL DEFAULT 'model_derived_reviewed'
             CHECK (origin_trust IN ('human_asserted','system_verified','model_derived_reviewed','external_untrusted'));",
        )?;
    }
    db.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS knowledge_revision_origin_trust_immutable
         BEFORE UPDATE OF origin_trust ON knowledge_revision
         WHEN NEW.origin_trust <> OLD.origin_trust
         BEGIN SELECT RAISE(ABORT, 'origin_trust is immutable'); END;",
    )?;
    Ok(())
}

/// v37: widen knowledge_object kind CHECK to 8 canonical kinds, allow `project` memory
/// scope, and add immutable `knowledge_revision.origin_trust`. Runs after all legacy
/// column-adding migrations so column lists below match both SCHEMA and upgraded tables.
/// [修改内容→影响范围→验证方式] Schema 39 纯索引修正：去掉 created_at DESC 让二级 rowid 逆序免临时排序，
/// inquiry_queue 复合索引补 updated_at ASC 消除 ORDER BY 最后列临时 B 树；不触碰任何数据表。
/// DROP + CREATE 与 user_version 同事务提交，重复执行幂等。
fn migrate_schema39_indexes(db: &Connection) -> Result<()> {
    db.execute_batch(
        "DROP INDEX IF EXISTS immune_events_time;
         DROP INDEX IF EXISTS inquiry_queue_status_pri;
         CREATE INDEX IF NOT EXISTS immune_events_time ON immune_events(created_at);
         CREATE INDEX IF NOT EXISTS inquiry_queue_status_pri
             ON inquiry_queue(status, priority DESC, updated_at ASC);",
    )?;
    Ok(())
}

#[cfg(test)]
mod schema39_index_tests {
    use super::*;

    #[test]
    fn schema39_indexes_match_queries_without_temp_btree() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Simulate an upgraded-from-v38 DB carrying old DESC index definition, then re-migrate.
        store
            .connection()
            .execute_batch(
                "DROP INDEX immune_events_time;
                 CREATE INDEX immune_events_time ON immune_events(created_at DESC);",
            )
            .unwrap();
        store
            .connection()
            .execute_batch("PRAGMA user_version = 38;")
            .unwrap();
        drop(store);
        let store = Store::open(dir.path()).unwrap();
        let uv: i64 = store
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(uv, SCHEMA_VERSION);

        let sql_immune: String = store
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'immune_events_time'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql_immune.contains("ON immune_events(created_at)"));
        assert!(!sql_immune.contains("DESC"));

        let plan_immune: String = store
            .connection()
            .prepare("EXPLAIN QUERY PLAN SELECT * FROM immune_events ORDER BY created_at DESC, rowid DESC LIMIT 100")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(
            !plan_immune.contains("TEMP B-TREE"),
            "immune order plan must not sort: {plan_immune}"
        );

        let plan_inquiry: String = store
            .connection()
            .prepare("EXPLAIN QUERY PLAN SELECT * FROM inquiry_queue WHERE status = 'open' AND attempts < 3 ORDER BY priority DESC, updated_at ASC LIMIT 10")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(
            !plan_inquiry.contains("TEMP B-TREE"),
            "inquiry order plan must not sort: {plan_inquiry}"
        );
    }
}

fn migrate_schema37(db: &Connection) -> Result<()> {
    migrate_origin_trust_column(db)?;

    rebuild_table_preserving(
        db,
        "knowledge_object",
        r#"CREATE TABLE knowledge_object_v37_new (
    knowledge_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    assertion_form TEXT,
    state TEXT NOT NULL,
    head_revision TEXT,
    revision_no INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (kind IN ('concept','topic','assertion','procedure','policy','episode','failure_pattern','inquiry')),
    CHECK (state IN ('active','draining','merged','split','retracted','deprecated','navigation_hidden'))
);"#,
        &[
            "knowledge_id",
            "kind",
            "assertion_form",
            "state",
            "head_revision",
            "revision_no",
            "created_at",
            "updated_at",
        ],
    )?;

    rebuild_table_preserving(
        db,
        "canonical_memory_event_log",
        r#"CREATE TABLE canonical_memory_event_log_v37_new (
    event_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    event_kind TEXT NOT NULL CHECK (event_kind IN (
        'observed','exposed','opened','applied','reviewed','consolidated',
        'invalidated','retired','merged','restored'
    )),
    knowledge_id TEXT,
    revision_id TEXT,
    capture_id TEXT,
    occurred_at TEXT,
    recorded_at TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    decision_id TEXT,
    payload_json TEXT NOT NULL DEFAULT '{}',
    request_hash TEXT NOT NULL,
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0)),
    CHECK (event_kind = 'observed' OR knowledge_id IS NOT NULL),
    CHECK (event_kind = 'observed' OR revision_id IS NOT NULL
        OR COALESCE(json_extract(payload_json,'$.legacy'),0) = 1)
);"#,
        &[
            "event_seq",
            "event_id",
            "event_kind",
            "knowledge_id",
            "revision_id",
            "capture_id",
            "occurred_at",
            "recorded_at",
            "scope_type",
            "scope_id",
            "decision_id",
            "payload_json",
            "request_hash",
        ],
    )?;

    rebuild_table_preserving(
        db,
        "canonical_memory_review_state_v2",
        r#"CREATE TABLE canonical_memory_review_state_v2_v37_new (
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    ease REAL NOT NULL DEFAULT 2.5,
    interval_days INTEGER NOT NULL DEFAULT 0,
    repetitions INTEGER NOT NULL DEFAULT 0,
    due_at TEXT NOT NULL,
    last_reviewed_at TEXT,
    last_quality INTEGER,
    importance REAL NOT NULL DEFAULT 0.5,
    review_count INTEGER NOT NULL DEFAULT 0,
    review_status TEXT NOT NULL DEFAULT 'scheduled'
        CHECK (review_status IN ('scheduled','retired')),
    last_event_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (knowledge_id,scope_type,scope_id),
    CHECK (ease >= 1.3),
    CHECK (last_quality IS NULL OR (last_quality >= 0 AND last_quality <= 5)),
    CHECK (importance >= 0 AND importance <= 1),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0)),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);"#,
        &[
            "knowledge_id",
            "scope_type",
            "scope_id",
            "ease",
            "interval_days",
            "repetitions",
            "due_at",
            "last_reviewed_at",
            "last_quality",
            "importance",
            "review_count",
            "review_status",
            "last_event_id",
            "created_at",
            "updated_at",
        ],
    )?;

    rebuild_table_preserving(
        db,
        "canonical_memory_review_watermark",
        r#"CREATE TABLE canonical_memory_review_watermark_v37_new (
    projection TEXT NOT NULL CHECK (projection IN ('legacy','scoped')),
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    occurred_seconds INTEGER NOT NULL,
    occurred_nanos INTEGER NOT NULL,
    event_order INTEGER NOT NULL,
    PRIMARY KEY (projection,knowledge_id,scope_type,scope_id),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0))
);"#,
        &[
            "projection",
            "knowledge_id",
            "scope_type",
            "scope_id",
            "occurred_seconds",
            "occurred_nanos",
            "event_order",
        ],
    )?;

    rebuild_table_preserving(
        db,
        "canonical_memory_access_state",
        r#"CREATE TABLE canonical_memory_access_state_v37_new (
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session','project')),
    scope_id TEXT NOT NULL DEFAULT '',
    recall_status TEXT NOT NULL DEFAULT 'active'
        CHECK (recall_status IN ('active','cooling','dormant','retired')),
    exposed_count INTEGER NOT NULL DEFAULT 0,
    opened_count INTEGER NOT NULL DEFAULT 0,
    applied_count INTEGER NOT NULL DEFAULT 0,
    last_exposed_at TEXT,
    last_opened_at TEXT,
    last_applied_at TEXT,
    last_event_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (knowledge_id,scope_type,scope_id),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type = 'project' AND length(trim(scope_id)) > 0)
        OR (scope_type IN ('harness','agent','session') AND length(scope_id) > 0)),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);"#,
        &[
            "knowledge_id",
            "scope_type",
            "scope_id",
            "recall_status",
            "exposed_count",
            "opened_count",
            "applied_count",
            "last_exposed_at",
            "last_opened_at",
            "last_applied_at",
            "last_event_id",
            "created_at",
            "updated_at",
        ],
    )?;

    Ok(())
}

type FkViolation = (String, Option<i64>, String, i64);
type FkMultiset = std::collections::HashMap<FkViolation, usize>;

fn foreign_key_violations(db: &Connection) -> Result<FkMultiset> {
    let mut statement = db.prepare("PRAGMA foreign_key_check")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    let mut counts: FkMultiset = FkMultiset::new();
    for row in rows {
        *counts.entry(row?).or_insert(0) += 1;
    }
    Ok(counts)
}

fn ensure_no_new_foreign_key_violations(db: &Connection, baseline: &FkMultiset) -> Result<()> {
    let after = foreign_key_violations(db)?;
    let pre_total: usize = baseline.values().sum();
    let post_total: usize = after.values().sum();
    let mut new_details: Vec<(FkViolation, usize)> = Vec::new();
    for (key, post_count) in &after {
        let pre_count = baseline.get(key).copied().unwrap_or(0);
        if *post_count > pre_count {
            new_details.push((key.clone(), post_count - pre_count));
        }
    }
    new_details.sort_by(|a, b| a.0.cmp(&b.0));
    let new_count: usize = new_details.iter().map(|(_, count)| *count).sum();
    if post_total > pre_total || new_count > 0 {
        return Err(EngineError::InvalidState(format!(
            "schema migration foreign_key_check failed: pre_total={pre_total}, post_total={post_total}, new_violations={new_count}, new_details(table,rowid,parent,fkid)={new_details:?}"
        )));
    }
    if post_total > 0 {
        eprintln!(
            "gswiki: warning: {post_total} pre-existing foreign key violation(s) remain unchanged after schema migration (metadata table,rowid,parent,fkid): {:?}",
            after.keys().collect::<Vec<_>>()
        );
    }
    Ok(())
}

/// Evaluation run manifests arrived with the retrieval contract: a run must record what
/// it measured (corpus/index/ranker/channel/set), or its numbers are not comparable.
fn migrate_eval_run_manifest(db: &Connection) -> Result<()> {
    for (column, definition) in [
        ("split", "TEXT"),
        ("ranker", "TEXT"),
        ("channel", "TEXT"),
        ("corpus_commit", "INTEGER"),
        ("index_commit", "INTEGER"),
        ("index_version", "TEXT"),
        ("eval_set_hash", "TEXT"),
        ("config_hash", "TEXT"),
        ("failures", "INTEGER"),
        ("leak_rate", "REAL"),
        ("metric_version", "INTEGER"),
        ("ablation", "TEXT"),
        ("recall_relaxed_at_5", "REAL"),
        ("recall_relaxed_at_10", "REAL"),
    ] {
        let present: bool = db
            .prepare("SELECT COUNT(*) FROM pragma_table_info('canonical_eval_run') WHERE name=?1")?
            .query_row([column], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)?;
        if !present {
            db.execute_batch(&format!(
                "ALTER TABLE canonical_eval_run ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    Ok(())
}

/// Durable jobs arrived with the client contract: requests return 202 + job id instead of
/// holding an HTTP connection open.
fn migrate_job(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_job (
            job_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('queued','running','succeeded','failed','cancelled')),
            owner TEXT NOT NULL,
            params_json TEXT NOT NULL,
            result_json TEXT,
            error TEXT,
            progress TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            cancel_requested INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT
        );
        CREATE INDEX IF NOT EXISTS job_state ON canonical_job(state, created_at);",
    )?;
    Ok(())
}

/// Capability tokens arrived with the trust layer. Fresh databases get the table from
/// SCHEMA; existing ones need it without touching knowledge tables.
fn migrate_access_token(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS access_token (
            token_id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            token_hash TEXT NOT NULL UNIQUE,
            scopes TEXT NOT NULL,
            created_at TEXT NOT NULL,
            expires_at TEXT,
            last_used_at TEXT,
            revoked_at TEXT
        );",
    )?;
    Ok(())
}

/// Browser session cookies arrived with the LAN web-auth work.
fn migrate_browser_session(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS browser_session (
            id_hash TEXT PRIMARY KEY,
            token_id TEXT NOT NULL,
            csrf_secret TEXT NOT NULL,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            last_seen_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS browser_session_token ON browser_session(token_id);",
    )?;
    Ok(())
}

/// Usage history arrived after the ranking shipped.
fn migrate_access_stat(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_access_stat (
            knowledge_id TEXT PRIMARY KEY,
            access_count INTEGER NOT NULL DEFAULT 0,
            last_accessed_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// Duplicate adjudication records arrived after the reader shipped.
fn migrate_duplicate_verdict(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_duplicate_verdict (
            name TEXT NOT NULL,
            left_id TEXT NOT NULL,
            right_id TEXT NOT NULL,
            verdict TEXT NOT NULL,
            rationale TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL,
            decided_at TEXT NOT NULL,
            left_revision TEXT,
            right_revision TEXT,
            PRIMARY KEY (name, left_id, right_id)
        );",
    )?;
    for column in ["left_revision", "right_revision"] {
        let present: bool = db
            .prepare("SELECT COUNT(*) FROM pragma_table_info('canonical_duplicate_verdict') WHERE name=?1")?
            .query_row([column], |row| row.get::<_, i64>(0))
            .map(|count| count > 0)?;
        if !present {
            db.execute_batch(&format!(
                "ALTER TABLE canonical_duplicate_verdict ADD COLUMN {column} TEXT;"
            ))?;
        }
    }
    Ok(())
}

/// Command intents arrived with the crash-safe command pipeline.
fn migrate_command_intent(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS command_intent (
            command_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('pending','applied','failed')),
            detail_json TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// Imported document bodies arrived after the first document import.
fn migrate_imported_section(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_imported_section (
            knowledge_id TEXT PRIMARY KEY,
            source_path TEXT NOT NULL,
            heading TEXT NOT NULL DEFAULT '',
            content TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            imported_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS imported_section_heading ON canonical_imported_section(heading);
        CREATE UNIQUE INDEX IF NOT EXISTS imported_section_identity
            ON canonical_imported_section(source_path, heading, content_hash);",
    )?;
    Ok(())
}

/// Skill domains arrived after the first skill import.
fn migrate_skill_domain(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_skill_domain (
            skill_id TEXT NOT NULL,
            domain TEXT NOT NULL,
            weight REAL NOT NULL DEFAULT 1.0,
            method TEXT NOT NULL DEFAULT 'harness',
            updated_at TEXT NOT NULL,
            PRIMARY KEY (skill_id, domain)
        );
        CREATE INDEX IF NOT EXISTS skill_domain_lookup ON canonical_skill_domain(domain);",
    )?;
    Ok(())
}

fn migrate_skill_review(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS canonical_skill_review (
            skill_id TEXT NOT NULL,
            reviewed_at TEXT NOT NULL,
            source TEXT NOT NULL,
            PRIMARY KEY (skill_id, reviewed_at, source)
        );",
    )?;
    Ok(())
}

fn migrate_skill_parser_version(db: &Connection) -> Result<()> {
    let present: bool = db
        .prepare(
            "SELECT COUNT(*) FROM pragma_table_info('canonical_skill') WHERE name='parser_version'",
        )?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !present {
        db.execute_batch(
            "ALTER TABLE canonical_skill ADD COLUMN parser_version INTEGER NOT NULL DEFAULT 1;",
        )?;
    }
    Ok(())
}

fn migrate_section_level(db: &Connection) -> Result<()> {
    let has_column: bool = db
        .prepare(
            "SELECT COUNT(*) FROM pragma_table_info('canonical_document_section') WHERE name='heading_level'",
        )?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !has_column {
        db.execute_batch(
            "ALTER TABLE canonical_document_section ADD COLUMN heading_level INTEGER NOT NULL DEFAULT 2;",
        )?;
    }
    Ok(())
}

fn migrate_memory_access(db: &Connection) -> Result<()> {
    let has_access: bool = db
        .prepare("SELECT COUNT(*) FROM pragma_table_info('canonical_memory_state') WHERE name='access_count'")?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !has_access {
        db.execute_batch(
            "ALTER TABLE canonical_memory_state ADD COLUMN access_count INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE canonical_memory_state ADD COLUMN last_accessed_at TEXT;",
        )?;
    }
    Ok(())
}

/// 记录最近一次读取该记忆的是哪个 Harness。没有这一列时
/// `record_access` 只能把 harness_id 丢弃，跨 Harness 使用审计无据可查。
fn migrate_memory_harness(db: &Connection) -> Result<()> {
    let has_harness: bool = db
        .prepare("SELECT COUNT(*) FROM pragma_table_info('canonical_memory_state') WHERE name='last_harness_id'")?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !has_harness {
        db.execute_batch("ALTER TABLE canonical_memory_state ADD COLUMN last_harness_id TEXT;")?;
    }
    Ok(())
}

/// v35 adds an independent recall axis without touching any access counters.
fn migrate_recall_status(db: &Connection) -> Result<()> {
    let present: bool = db
        .prepare("SELECT COUNT(*) FROM pragma_table_info('canonical_memory_access_state') WHERE name='recall_status'")?
        .query_row([], |row| row.get::<_, i64>(0))
        .map(|count| count > 0)?;
    if !present {
        db.execute_batch(
            "ALTER TABLE canonical_memory_access_state
             ADD COLUMN recall_status TEXT NOT NULL DEFAULT 'active'
             CHECK (recall_status IN ('active','cooling','dormant','retired'));",
        )?;
    }
    Ok(())
}

type LegacyReviewEvent = (String, String, String, u8, f64, f64, u32, u32, String);

/// Copy only facts that the legacy review log actually recorded. In particular,
/// no scoped SM2 row is synthesized: global repetitions and counts cannot be
/// attributed retroactively to an individual harness, agent, or session.
fn migrate_memory_event_log(db: &Connection) -> Result<()> {
    let events: Vec<LegacyReviewEvent> = {
        let mut statement = db.prepare(
            "SELECT event_id,knowledge_id,harness_id,quality,previous_ease,next_ease,
                    previous_interval_days,next_interval_days,reviewed_at
             FROM canonical_memory_event ORDER BY reviewed_at,event_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (
        event_id,
        knowledge_id,
        harness_id,
        quality,
        previous_ease,
        next_ease,
        previous_interval_days,
        next_interval_days,
        reviewed_at,
    ) in events
    {
        let already_live: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM canonical_memory_event_log WHERE event_id=?1)",
            [&event_id],
            |row| row.get(0),
        )?;
        if already_live {
            // A v33 live row already carries the canonical business payload and
            // its own hash. Re-running migration must not replace it with a
            // synthesized legacy payload merely because the old table also exists.
            continue;
        }
        let scope = crate::memory_event::MemoryScope::harness(&harness_id).or_else(|error| {
            if harness_id.trim().is_empty() {
                crate::memory_event::MemoryScope::harness("unknown")
            } else {
                Err(error)
            }
        })?;
        let mut payload =
            crate::memory_event::reviewed_event_payload(quality, None, &scope.scope_id);
        payload["legacy"] = serde_json::json!(true);
        payload["previous_ease"] = serde_json::json!(previous_ease);
        payload["next_ease"] = serde_json::json!(next_ease);
        payload["previous_interval_days"] = serde_json::json!(previous_interval_days);
        payload["next_interval_days"] = serde_json::json!(next_interval_days);
        let event = crate::memory_event::NewMemoryEvent {
            event_id,
            event_kind: crate::memory_event::MemoryEventKind::Reviewed,
            knowledge_id: Some(knowledge_id),
            revision_id: None,
            capture_id: None,
            occurred_at: Some(reviewed_at.clone()),
            scope,
            decision_id: None,
            payload,
        };
        crate::memory_event::append_legacy_memory_event_on_connection(db, &event, &reviewed_at)?;
    }
    Ok(())
}

/// Rebuild only the independent ordering watermarks. No review/access counter is
/// inferred: v33 backfill rows are excluded from every scoped live projection.
fn migrate_memory_review_watermark(db: &Connection) -> Result<()> {
    let legacy: Vec<(String, String, i64)> = {
        let mut statement = db.prepare(
            "SELECT knowledge_id,reviewed_at,rowid FROM canonical_memory_event
             ORDER BY reviewed_at,rowid",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (knowledge_id, reviewed_at, event_order) in legacy {
        crate::memory_event::advance_review_watermark_on_connection(
            db,
            crate::memory_event::ReviewWatermarkProjection::Legacy,
            &knowledge_id,
            &crate::memory_event::MemoryScope::global(),
            &reviewed_at,
            event_order,
        )?;
    }

    let scoped: Vec<(String, String, String, String, i64)> = {
        let mut statement = db.prepare(
            "SELECT knowledge_id,scope_type,scope_id,
                    COALESCE(occurred_at,recorded_at),event_seq
             FROM canonical_memory_event_log
             WHERE event_kind IN ('reviewed','retired','restored')
               AND json_extract(payload_json,'$.axis')='review'
               AND COALESCE(json_extract(payload_json,'$.legacy'),0)=0
             ORDER BY COALESCE(occurred_at,recorded_at),event_seq",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (knowledge_id, scope_type, scope_id, occurred_at, event_order) in scoped {
        let scope_type = crate::memory_event::MemoryScopeType::from_db_str(&scope_type)
            .ok_or_else(|| {
                EngineError::InvalidData(format!("unknown review watermark scope {scope_type}"))
            })?;
        let scope = crate::memory_event::MemoryScope::new(scope_type, &scope_id)?;
        crate::memory_event::advance_review_watermark_on_connection(
            db,
            crate::memory_event::ReviewWatermarkProjection::Scoped,
            &knowledge_id,
            &scope,
            &occurred_at,
            event_order,
        )?;
    }
    Ok(())
}

fn migrate_workshop_kind(db: &Connection) -> Result<()> {
    let definition: Option<String> = db.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='canonical_workshop_proposal'",
        [],
        |row| row.get(0),
    ).optional()?;
    let Some(definition) = definition else {
        return Ok(());
    };
    if definition.contains("'summary'") {
        return Ok(());
    }
    db.execute_batch(
        "DROP INDEX IF EXISTS workshop_proposal_status;
         ALTER TABLE canonical_workshop_proposal RENAME TO canonical_workshop_proposal_v5;
         CREATE TABLE canonical_workshop_proposal (
            proposal_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL CHECK(kind IN ('relation','merge','prune','summary')),
            dataset_split TEXT NOT NULL CHECK(dataset_split IN ('train','validation','test')),
            fingerprint TEXT NOT NULL UNIQUE,
            model TEXT NOT NULL,
            actor TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            evidence_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK(status IN ('proposed','needs_evidence','rejected','applied')),
            validation_json TEXT NOT NULL,
            result_json TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
         );
         INSERT INTO canonical_workshop_proposal
            SELECT * FROM canonical_workshop_proposal_v5;
         DROP TABLE canonical_workshop_proposal_v5;
         CREATE INDEX workshop_proposal_status
            ON canonical_workshop_proposal(status,kind,created_at);",
    )?;
    Ok(())
}

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    db: Connection,
    /// Held by the one process allowed to own the data directory (serve, gc, restore,
    /// bulk maintenance). Short-lived CLI writes do not take it; the lock is advisory and
    /// exists so two long-lived writers fail fast with a clear message instead of
    /// discovering each other through a 30-second busy timeout.
    writer_lock: Option<fs::File>,
}

impl Store {
    /// Open a read-only connection to an already-initialized store.
    ///
    /// WAL allows concurrent readers alongside one writer, so the HTTP layer
    /// serves reads from a pool of these instead of serializing every request
    /// behind the writer's mutex. A read-only handle cannot run migrations, so
    /// the caller must open the writer first.
    pub fn open_read_only(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let db = Connection::open_with_flags(
            root.join("gswiki.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // Several MCP server processes share one database file. A short timeout
        // turns ordinary write contention into "database is locked" errors.
        db.busy_timeout(Duration::from_secs(30))?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure_supported_schema_version(version)?;
        db.execute_batch("PRAGMA synchronous = NORMAL;")?;
        db.execute_batch("PRAGMA query_only = ON; PRAGMA foreign_keys = ON;")?;
        Ok(Self {
            root,
            db,
            writer_lock: None,
        })
    }

    /// Open the store as the exclusive owner of this data directory.
    ///
    /// Used by `serve`, `gc`, `restore` and bulk maintenance. A second owner gets a clear
    /// error instead of racing on WAL writes.
    pub fn open_exclusive(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        let lock_path = root.join("gswiki.writer.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        fs2::FileExt::try_lock_exclusive(&file).map_err(|_| {
            EngineError::InvalidState(format!(
                "another gswiki process owns {}; stop it first (the lock is advisory for \
                 long-lived writers: serve, gc, restore)",
                lock_path.display()
            ))
        })?;
        let mut store = Self::open(&root)?;
        store.writer_lock = Some(file);
        Ok(store)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        let db = Connection::open(root.join("gswiki.db"))?;
        harden_permissions(&root);
        // Several MCP server processes share one database file. A short timeout
        // turns ordinary write contention into "database is locked" errors.
        db.busy_timeout(Duration::from_secs(30))?;
        // Read and gate user_version before switching journal_mode so a newer database
        // is never touched by WAL sidecar creation or by DDL meant for older schemas.
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure_supported_schema_version(version)?;
        // WAL + synchronous=NORMAL is the standard production pairing: commits are
        // durable against an application crash, only an OS/power failure can lose the
        // last transactions. Default FULL cost a measured fsync per query, which made a
        // 50-query batch take 183s against 2.1s with writes skipped.
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )?;
        // The version is read once and is the only thing that decides whether schema
        // work runs. A database already at SCHEMA_VERSION is opened without any DDL, so a
        // read-only command cannot take a write lock just by opening the store.
        if version < SCHEMA_VERSION {
            // v37 rebuilds knowledge_object which 11 child tables reference. SQLite ignores
            // PRAGMA foreign_keys inside a transaction, so switch it off before BEGIN IMMEDIATE.
            // SCHEMA is idempotent (CREATE IF NOT EXISTS) and no longer writes a version
            // itself. Keep DDL, data backfill, and the version marker in one transaction
            // so a failed upgrade leaves the old library both readable and version-stable.
            // Baseline pre-existing violations (legacy imports ran with FK off) so we can
            // reject any violation introduced by the rebuild while not blocking upgrades
            // of a database that already carried unrelated historical orphans.
            let pre_fk_violations = foreign_key_violations(&db)?;
            db.execute_batch("PRAGMA foreign_keys = OFF;")?;
            db.execute_batch("BEGIN IMMEDIATE;")?;
            let migrated = (|| {
                db.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
                db.execute_batch(SCHEMA)?;
                migrate_workshop_kind(&db)?;
                migrate_memory_access(&db)?;
                migrate_memory_harness(&db)?;
                migrate_recall_status(&db)?;
                migrate_memory_event_log(&db)?;
                migrate_memory_review_watermark(&db)?;
                migrate_section_level(&db)?;
                migrate_relation_types(&db)?;
                migrate_skill_parser_version(&db)?;
                migrate_skill_review(&db)?;
                migrate_skill_domain(&db)?;
                migrate_imported_section(&db)?;
                migrate_duplicate_verdict(&db)?;
                migrate_access_stat(&db)?;
                migrate_fs_proposal(&db)?;
                migrate_access_token(&db)?;
                migrate_browser_session(&db)?;
                migrate_projection_state(&db)?;
                migrate_command_intent(&db)?;
                migrate_eval_run_manifest(&db)?;
                migrate_job(&db)?;
                migrate_outbox_commit_seq(&db)?;
                migrate_schema37(&db)?;
                migrate_schema39_indexes(&db)?;
                db.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
                Ok::<(), crate::EngineError>(())
            })();
            match migrated {
                Ok(()) => {
                    if let Err(error) = db.execute_batch("COMMIT;") {
                        let _ = db.execute_batch("ROLLBACK;");
                        let _ = db.execute_batch("PRAGMA foreign_keys = ON;");
                        return Err(error.into());
                    }
                    db.execute_batch("PRAGMA foreign_keys = ON;")?;
                    ensure_no_new_foreign_key_violations(&db, &pre_fk_violations)?;
                }
                Err(error) => {
                    let _ = db.execute_batch("ROLLBACK;");
                    let _ = db.execute_batch("PRAGMA foreign_keys = ON;");
                    return Err(error);
                }
            }
        }
        // Schema 35 predates G, so both upgrades and already-current databases need
        // this idempotent metadata initialization. Existing nonzero G is never reset.
        crate::retrieval::ensure_retrieval_generation(&db)?;
        fs::create_dir_all(root.join("artifacts"))?;
        Ok(Self {
            root,
            db,
            writer_lock: None,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("gswiki.db")
    }

    pub fn artifact_store(&self) -> Result<crate::ArtifactStore> {
        crate::ArtifactStore::new(self.root.join("artifacts"))
    }

    pub fn save_manifest(&self, manifest: &AuditManifest) -> Result<()> {
        self.db.execute(
            "INSERT INTO audit_operations (
                operation_id, audit_id, snapshot_id, status_json, coverage_json,
                manifest_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(operation_id) DO UPDATE SET
                snapshot_id = excluded.snapshot_id,
                status_json = excluded.status_json,
                coverage_json = excluded.coverage_json,
                manifest_json = excluded.manifest_json,
                updated_at = excluded.updated_at",
            params![
                manifest.operation_id.as_str(),
                manifest.audit_id.as_str(),
                manifest.snapshot_id.as_str(),
                serde_json::to_string(&manifest.status)?,
                serde_json::to_string(&manifest.coverage)?,
                serde_json::to_string(manifest)?,
                manifest.created_at.to_rfc3339(),
                manifest.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn load_manifest(&self, operation_id: &OperationId) -> Result<AuditManifest> {
        self.db
            .query_row(
                "SELECT manifest_json FROM audit_operations WHERE operation_id = ?1",
                [operation_id.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| EngineError::NotFound(format!("operation {operation_id}")))?
            .pipe_json()
    }

    pub fn attach_artifact(
        &self,
        operation_id: &OperationId,
        kind: &str,
        artifact: &ArtifactRef,
    ) -> Result<()> {
        self.db.execute(
            "INSERT INTO audit_artifacts (
                operation_id, artifact_id, kind, hash, bytes, media_type
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(operation_id, kind, artifact_id) DO UPDATE SET
                hash = excluded.hash, bytes = excluded.bytes, media_type = excluded.media_type",
            params![
                operation_id.as_str(),
                artifact.artifact_id.as_str(),
                kind,
                artifact.hash.as_str(),
                artifact.bytes as i64,
                artifact.media_type,
            ],
        )?;
        Ok(())
    }

    pub fn list_artifacts(&self, operation_id: &OperationId) -> Result<Vec<(String, ArtifactRef)>> {
        let mut statement = self.db.prepare(
            "SELECT artifact_id, kind, hash, bytes, media_type
             FROM audit_artifacts WHERE operation_id = ?1 ORDER BY kind, artifact_id",
        )?;
        let rows = statement.query_map([operation_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut artifacts = Vec::new();
        for row in rows {
            let (artifact_id, kind, hash, bytes, media_type) = row?;
            let bytes = u64::try_from(bytes)
                .map_err(|_| EngineError::InvalidData("negative artifact size".into()))?;
            let artifact = ArtifactRef {
                artifact_id: gswiki_domain::ArtifactId::from_value(artifact_id)
                    .map_err(EngineError::InvalidData)?,
                hash: gswiki_domain::ContentHash::from_value(hash)
                    .map_err(EngineError::InvalidData)?,
                bytes,
                media_type,
            };
            artifacts.push((kind, artifact));
        }
        Ok(artifacts)
    }

    pub fn legacy_counts(&self) -> Result<(u64, u64, u64)> {
        let nodes = self
            .db
            .query_row("SELECT COUNT(*) FROM legacy_records", [], |r| {
                r.get::<_, i64>(0)
            })?;
        let relations = self
            .db
            .query_row("SELECT COUNT(*) FROM legacy_relations", [], |r| {
                r.get::<_, i64>(0)
            })?;
        let quarantined = self.db.query_row(
            "SELECT COUNT(*) FROM legacy_relations WHERE normalization_status = 'quarantine'",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        Ok((nodes as u64, relations as u64, quarantined as u64))
    }

    pub fn connection(&self) -> &Connection {
        &self.db
    }

    pub(crate) fn connection_mut(&mut self) -> &mut Connection {
        &mut self.db
    }
}

/// Keep the knowledge base readable only by its owner.
///
/// The SQLite file *is* the data: anyone who can read it has the whole corpus, with no
/// HTTP layer in the way. A 0644 database on a multi-user machine leaks every captured
/// observation to every other account, so the file mode — not a bearer token — is the
/// real trust boundary for local access.
///
/// Best effort by design: a hardened failure must not stop the service, but it is
/// reported so the operator can see it.
#[cfg(unix)]
fn harden_permissions(root: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Err(error) = fs::set_permissions(root, fs::Permissions::from_mode(0o700)) {
        eprintln!(
            "gswiki: could not restrict data directory {} to 0700: {error}",
            root.display()
        );
    }
    for name in ["gswiki.db", "gswiki.db-wal", "gswiki.db-shm"] {
        let path = root.join(name);
        if path.exists() {
            if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                eprintln!(
                    "gswiki: could not restrict {} to 0600: {error}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(not(unix))]
fn harden_permissions(_root: &Path) {}

trait PipeJson {
    fn pipe_json<T: serde::de::DeserializeOwned>(self) -> Result<T>;
}

impl PipeJson for String {
    fn pipe_json<T: serde::de::DeserializeOwned>(self) -> Result<T> {
        Ok(serde_json::from_str(&self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gswiki_domain::SnapshotId;

    #[test]
    fn manifests_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let manifest = AuditManifest::new(OperationId::new(), SnapshotId::new());
        store.save_manifest(&manifest).unwrap();
        assert_eq!(
            store.load_manifest(&manifest.operation_id).unwrap(),
            manifest
        );
    }

    #[test]
    fn newer_schema_version_is_refused_before_wal_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gswiki.db");
        drop(Store::open(directory.path()).unwrap());
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA user_version = 999;")
            .unwrap();
        drop(connection);
        let wal_path = directory.path().join("gswiki.db-wal");

        assert!(matches!(
            Store::open(directory.path()),
            Err(EngineError::InvalidState(_))
        ));
        assert!(matches!(
            Store::open_read_only(directory.path()),
            Err(EngineError::InvalidState(_))
        ));
        assert!(
            !wal_path.exists(),
            "opening a newer schema must not create WAL sidecars"
        );

        let check = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = check
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let journal_mode: String = check
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 999);
        assert_eq!(
            journal_mode, "delete",
            "refusal must precede switching journal_mode to WAL"
        );
    }
}
