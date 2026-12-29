//! 前端共享类型：与 HTTP API 响应对齐。

export interface KnowledgeItem {
  knowledge_id: string;
  revision_id: string;
  kind: string;
  title: string;
  summary: string;
  grounding?: string | null;
  usability?: number | null;
  recall_status?: string | null;
  validity?: string | null;
  direct_relevance?: number | null;
  relevance?: number | null;
  match_routes?: string[] | string | null;
  conflicted?: boolean;
  conflict_state?: string | null;
}
export interface TraceStage {
  stage: string;
  sequence: number;
  input_count: number;
  output_count: number;
  rejected_count: number;
  artifact_hash?: string;
}
export interface SearchOutcome {
  operation_id: string;
  decision_id?: string | null;
  snapshot_id: string;
  slice: {
    items: KnowledgeItem[];
    next_cursor: string | null;
    coverage: { returned: number; omitted: number; complete: boolean };
  };
  candidate_root: { hash: string };
  fusion_root: { hash: string };
  trace: { stages: TraceStage[] };
  audit_status: string;
  cache: string;
}
export interface CanonicalPayloadBody {
  name?: string;
  summary?: string;
  description?: string;
  claim_text?: string;
  evidence_count?: number;
  relation?: {
    predicate_id: string;
    participants: Array<{ role_id: string; target: { target?: string; id?: string; value?: string } }>;
  };
}
export interface CanonicalDetail {
  knowledge_id: string;
  kind: string;
  state: string;
  revision_no: number;
  head_revision: string | null;
  // CanonicalPayload 序列化为 { payload: 类型名, value: 正文 }，旧响应直接平铺字段。
  payload: CanonicalPayloadBody & {
    payload?: string;
    value?: CanonicalPayloadBody;
  };
  identity?: {
    requested?: string;
    resolved?: string;
    redirected?: boolean;
  } | null;
  signal?: {
    recall_status?: string | null;
    [key: string]: unknown;
  } | null;
  validity?: string | null;
  recall_status?: string | null;
  grounding?: string | null;
  usability?: number | null;
}
export interface EvidenceChain {
  effect: string;
  evidence: Array<{
    evidence_id: string;
    connector: string;
    external_id: string;
    locator: string;
    excerpt: string;
    content_hash: string;
    observed_at: string;
  }>;
}

export interface SummaryDraft {
  knowledge_id: string;
  expected_revision: string;
  current_summary: string;
  draft: string;
  method: string;
  status: string;
  evidence_ids: string[];
}
export interface WorkshopProposal {
  proposal_id: string;
  kind: 'relation' | 'merge' | 'prune' | 'summary';
  dataset_split: 'train' | 'validation' | 'test';
  model: string;
  status: 'proposed' | 'needs_evidence' | 'rejected' | 'applied';
  payload: {
    predicate_id?: string;
    subject_id?: string;
    object_id?: string;
    rationale?: string;
    confidence?: number;
    action?: string;
    survivor?: string;
    merged?: string;
    knowledge_id?: string;
    summary?: string;
  };
  evidence_ids: string[];
  validation_errors: string[];
  quality: {
    score: number;
    evidence_count: number;
    independent_sources: number;
    model_confidence: number;
  };
}
export interface OrganizationDiagnostics {
  duplicate_groups: number;
  orphan_objects: number;
  missing_evidence_revisions: number;
}
export interface PairHint {
  subject_id: string;
  object_id: string;
  shared_terms: string[];
  semantic_score: number | null;
  review_priority: number;
  priority_reason: string;
}
export interface ModelEvaluation {
  model: string;
  dataset_split: string;
  total: number;
  proposed: number;
  needs_evidence: number;
  rejected: number;
  applied: number;
  mean_quality: number;
}
export interface WorkshopReview {
  items: WorkshopProposal[];
  evaluations: ModelEvaluation[];
}
export interface MiningContext {
  pair_hints: PairHint[];
  diagnostics: OrganizationDiagnostics;
  evaluations: ModelEvaluation[];
  evaluation_mode: boolean;
}

export interface DocumentSummary {
  document_id: string;
  source_path: string;
  title: string;
  summary: string;
  tags: string[];
  section_count: number;
  char_count: number;
  quality: string;
  updated_at: string;
}
export interface DocumentSection {
  section_index: number;
  heading: string;
  level: number;
  content: string;
  knowledge_id: string | null;
}
export interface DocumentDetail extends DocumentSummary {
  sections: DocumentSection[];
}
export interface QualityReport {
  documents: number;
  by_quality: Record<string, number>;
}


export interface OpsReport {
  report: {
    total: number;
    chainable: number;
    cross_domain: number;
    multi_type_relations: number;
    type_diversity: { family: string; subfamily: string; count: number }[];
    legacy: { semantic_relations: number; semantic_promoted: number; semantic_lost: number };
  };
  integrity: {
    claims: number;
    conflicted_or_expired: number;
    without_validity_window: number;
    average_usability: number;
    by_grounding: { grounding: string; count: number }[];
  };
  domains: { assigned: number; distinct_domains: number };
}

export interface AgentSummary {
  state: string;
  calls: number;
  tokens: number;
  proposals_created: number;
  proposals_rejected: number;
  items_skipped: number;
  elapsed_ms: number;
  notes: string[];
}

export interface SkillReport {
  total: number;
  model_invocable: number;
  average_usability: number;
  with_declared_review: number;
  references: number;
  unresolved_references: number;
  by_harness: Array<{ harness: string; skills: number }>;
  by_state: Array<{ state: string; count: number }>;
  shared_names: Array<{ name: string; harnesses: number; variants: number }>;
  trigger_conflicts: Array<{ trigger: string; claimed_by: number }>;
}


export interface ProviderStatus {
  role: string;
  provider: string;
  state: { state: string; stage?: string; message?: string; model?: string; dim?: number; latency_ms?: number };
}

export interface SettingsResponse {
  config: Record<string, Record<string, unknown>>;
  status: ProviderStatus[];
  warnings: string[];
  vectors: {
    lifecycle: string;
    usable: boolean;
    vectors: number;
    provider_model: string;
    provider_dim: number;
    index_model: string | null;
    index_dim: number | null;
  };
  config_path?: string;
}
