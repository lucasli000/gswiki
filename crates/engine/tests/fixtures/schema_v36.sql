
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
    CHECK (kind IN ('concept','topic','assertion')),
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
    UNIQUE (knowledge_id, revision_no),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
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
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session')),
    scope_id TEXT NOT NULL DEFAULT '',
    decision_id TEXT,
    payload_json TEXT NOT NULL DEFAULT '{}',
    request_hash TEXT NOT NULL,
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type <> 'global' AND length(scope_id) > 0)),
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
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session')),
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
        OR (scope_type <> 'global' AND length(scope_id) > 0)),
    FOREIGN KEY (knowledge_id) REFERENCES knowledge_object(knowledge_id)
);
CREATE INDEX IF NOT EXISTS memory_review_scoped_due
ON canonical_memory_review_state_v2(scope_type,scope_id,review_status,due_at);

-- O(1) max(occurred_seconds,occurred_nanos,event_order) per independent review
-- projection. Scoped order is event_log.event_seq; legacy order is its rowid.
CREATE TABLE IF NOT EXISTS canonical_memory_review_watermark (
    projection TEXT NOT NULL CHECK (projection IN ('legacy','scoped')),
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session')),
    scope_id TEXT NOT NULL DEFAULT '',
    occurred_seconds INTEGER NOT NULL,
    occurred_nanos INTEGER NOT NULL,
    event_order INTEGER NOT NULL,
    PRIMARY KEY (projection,knowledge_id,scope_type,scope_id),
    CHECK ((scope_type = 'global' AND scope_id = '')
        OR (scope_type <> 'global' AND length(scope_id) > 0))
);

-- Scoped access is independent of review state. Legacy record_access counters
-- are never copied into this projection or treated as opened/applied evidence.
CREATE TABLE IF NOT EXISTS canonical_memory_access_state (
    knowledge_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('global','harness','agent','session')),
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
        OR (scope_type <> 'global' AND length(scope_id) > 0)),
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
