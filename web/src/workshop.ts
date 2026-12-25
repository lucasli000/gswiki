//! 工坊面板：候选提案、成对提示、模型评估与审核操作。

import { state, element, previewText, toast, setLoading, shortId, download } from './state';
import { api } from './api';
import { governanceGate, fetchCurrentActor, renderChangesetPanel } from './governance-panel';
import type { MiningContext, WorkshopProposal, WorkshopReview, OrganizationDiagnostics } from './types';

let workshopActor: string | null = null;
let workshopActorRequested = false;

function ensureWorkshopActor(): void {
  if (workshopActorRequested) return;
  workshopActorRequested = true;
  void fetchCurrentActor(api).then((actor) => {
    workshopActor = actor;
    if (state.proposals.length > 0) renderProposals();
  });
}

export async function loadWorkshop(generateContext = false) {
  ensureWorkshopActor();
  const sequence = ++state.workshopSequence;
  const mineButton = element<HTMLButtonElement>('mine-button');
  const refreshButton = element<HTMLButtonElement>('refresh-workshop');
  mineButton.disabled = true;
  refreshButton.disabled = true;
  mineButton.textContent = generateContext ? '正在生成证据包…' : '生成 LLM 挖掘上下文';
  try {
    if (generateContext) {
      const query = state.query.trim() || '知识';
      const [context, review] = await Promise.all([
        api<MiningContext>('/workshop/mine', {
          method: 'POST', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ query, limit: 12, evaluation_mode: false }),
        }),
        api<WorkshopReview>('/workshop/proposals?limit=100'),
      ]);
      if (sequence !== state.workshopSequence) return;
      state.pairHints = context.pair_hints;
      state.diagnostics = context.diagnostics;
      state.evaluations = context.evaluations;
      state.proposals = review.items;
      toast(`已生成 ${context.pair_hints.length} 个复核候选对；未写入 Canonical`);
    } else {
      const [review, diagnostics] = await Promise.all([
        api<WorkshopReview>('/workshop/proposals?limit=100'),
        api<OrganizationDiagnostics>('/organize/diagnostics?limit=20'),
      ]);
      if (sequence !== state.workshopSequence) return;
      state.proposals = review.items;
      state.evaluations = review.evaluations;
      state.diagnostics = diagnostics;
    }
    renderWorkshop();
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  } finally {
    if (sequence === state.workshopSequence) {
      mineButton.disabled = false;
      refreshButton.disabled = false;
      mineButton.textContent = '生成 LLM 挖掘上下文';
    }
  }
}

export function renderWorkshop() {
  element('proposal-count').textContent = String(state.proposals.length);
  const diagnostics = element('diagnostics-summary');
  diagnostics.replaceChildren();
  const report = state.diagnostics;
  const metrics: Array<[string, number]> = [
    ['重复标题组', report?.duplicate_groups ?? 0],
    ['孤立节点', report?.orphan_objects ?? 0],
    ['缺证据修订', report?.missing_evidence_revisions ?? 0],
  ];
  metrics.forEach(([label, value]) => {
    const card = document.createElement('div');
    card.className = 'diagnostic-metric';
    const number = document.createElement('b');
    number.textContent = String(value);
    card.append(number, document.createTextNode(label));
    diagnostics.append(card);
  });
  renderPairHints();
  renderProposals();
  renderEvaluations();
}

export function renderPairHints() {
  const container = element('pair-hints');
  container.replaceChildren();
  element('pair-count').textContent = String(state.pairHints.length);
  if (state.pairHints.length === 0) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '当前没有候选对。点击“生成 LLM 挖掘上下文”分析当前检索主题。';
    container.append(empty);
    return;
  }
  state.pairHints.slice(0, 8).forEach((hint) => {
    const card = document.createElement('article');
    card.className = 'pair-card';
    const left = document.createElement('code');
    left.textContent = shortId(hint.subject_id);
    const right = document.createElement('code');
    right.textContent = `↔ ${shortId(hint.object_id)}`;
    const reason = document.createElement('span');
    const semantic = hint.semantic_score === null ? '无向量' : `语义 ${hint.semantic_score.toFixed(3)}`;
    reason.textContent = `${semantic} · 优先级 ${hint.review_priority.toFixed(2)} · ${hint.shared_terms.join(' / ') || hint.priority_reason}`;
    card.append(left, right, reason);
    container.append(card);
  });
}

export function renderProposals() {
  const container = element('proposal-list');
  container.replaceChildren();
  if (state.proposals.length === 0) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '暂无模型提案。LLM 可通过 MCP knowledge_propose 自主提交，发布前仍需证据质量门。';
    container.append(empty);
    return;
  }
  const statusNames = { proposed: '待确认', needs_evidence: '缺证据', rejected: '已拒绝', applied: '已应用' };
  state.proposals.forEach((proposal) => {
    const card = document.createElement('article');
    card.className = 'proposal-card';
    card.dataset.proposalId = proposal.proposal_id;
    const top = document.createElement('div');
    top.className = 'proposal-top';
    const title = document.createElement('strong');
    title.textContent = proposal.kind === 'relation'
      ? proposal.payload.predicate_id ?? '关系提案'
      : proposal.kind === 'summary' ? '摘要修订候选' : `${proposal.kind} 清洗`;
    const status = document.createElement('span');
    status.className = `proposal-badge ${proposal.status}`;
    status.textContent = statusNames[proposal.status];
    const split = document.createElement('span');
    split.className = 'proposal-badge';
    split.textContent = proposal.dataset_split;
    top.append(title, status, split);
    const rationale = document.createElement('p');
    rationale.textContent = proposal.payload.rationale ?? '模型未提供理由。';
    const quality = document.createElement('small');
    quality.textContent = `质量 ${(proposal.quality.score * 100).toFixed(0)} · 证据 ${proposal.quality.evidence_count} · 独立来源 ${proposal.quality.independent_sources} · 模型置信 ${(proposal.quality.model_confidence * 100).toFixed(0)}（不计入质量分）`;
    const bar = document.createElement('div');
    bar.className = 'quality-bar';
    const fill = document.createElement('i');
    fill.style.width = `${Math.round(proposal.quality.score * 100)}%`;
    bar.append(fill);
    const provenance = document.createElement('small');
    provenance.textContent = `${proposal.model} · ${proposal.proposal_id}`;
    card.append(top, rationale, quality, bar, provenance);
    if (proposal.validation_errors.length > 0) {
      const errors = document.createElement('small');
      errors.className = 'proposal-errors';
      errors.textContent = proposal.validation_errors.join('；');
      card.append(errors);
    }
    const actions = document.createElement('div');
    actions.className = 'proposal-actions';
    const applyGate = governanceGate(proposal, workshopActor);
    const apply = document.createElement('button');
    apply.type = 'button';
    apply.className = 'apply-proposal';
    apply.disabled = !applyGate.canPublish;
    apply.textContent = proposal.kind === 'relation'
      ? '确认发布关系'
      : proposal.kind === 'summary' ? '确认发布摘要修订' : '确认执行清洗';
    apply.addEventListener('click', () => void applyProposal(proposal.proposal_id));
    const gateReason = document.createElement('p');
    gateReason.className = 'gate-reason apply-gate-reason';
    gateReason.textContent = applyGate.reason;
    actions.append(apply, gateReason);
    if (proposal.status === 'proposed' || proposal.status === 'needs_evidence') {
      const reject = document.createElement('button');
      reject.type = 'button';
      reject.textContent = '驳回';
      reject.addEventListener('click', () => void rejectProposal(proposal.proposal_id));
      actions.append(reject);
    }
    card.append(actions);
    container.append(card);
  });
}

export function renderEvaluations() {
  const container = element('evaluation-list');
  container.replaceChildren();
  if (state.evaluations.length === 0) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '提案积累后，这里按模型与数据分层统计质量，不用于训练模型权重。';
    container.append(empty);
    return;
  }
  state.evaluations.slice(0, 8).forEach((evaluation) => {
    const card = document.createElement('div');
    card.className = 'evaluation-card';
    const model = document.createElement('b');
    model.textContent = evaluation.model;
    const split = document.createElement('span');
    split.textContent = evaluation.dataset_split;
    const counts = document.createElement('span');
    counts.textContent = `候选 ${evaluation.total} · 待确认 ${evaluation.proposed} · 缺证据 ${evaluation.needs_evidence} · 拒绝 ${evaluation.rejected} · 应用 ${evaluation.applied} · 平均质量 ${evaluation.mean_quality.toFixed(2)}`;
    card.append(model, split, counts);
    container.append(card);
  });
}

export async function applyProposal(proposalId: string) {
  const proposal = state.proposals.find((item) => item.proposal_id === proposalId);
  if (proposal && !governanceGate(proposal, workshopActor).canPublish) return;
  try {
    const result = await api(`/workshop/proposals/${encodeURIComponent(proposalId)}/apply`, {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ confirmed: true }),
    });
    toast('提案已应用并写入 Canonical 审计');
    await loadWorkshop(false);
    const selectedId = state.selectedId;
    if (selectedId) {
      window.dispatchEvent(new CustomEvent('gswiki:select-knowledge', { detail: { id: selectedId } }));
    }
    renderChangesetPanel(document, result, `提案 ${proposalId} 已应用（changeset）`);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    for (const card of Array.from(document.querySelectorAll<HTMLElement>('.proposal-card'))) {
      if (card.dataset.proposalId !== proposalId) continue;
      let alertBox = card.querySelector('.apply-error') as HTMLElement | null;
      if (!alertBox) {
        alertBox = document.createElement('p');
        alertBox.className = 'apply-error proposal-errors';
        alertBox.setAttribute('role', 'alert');
        card.append(alertBox);
      }
      alertBox.textContent = `发布被服务端拒绝：${message}`;
    }
    toast(message);
  }
}

export async function rejectProposal(proposalId: string) {
  try {
    await api(`/workshop/proposals/${encodeURIComponent(proposalId)}/reject`, {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ reason: '用户在知识整理工作台驳回' }),
    });
    toast('提案已驳回，Canonical 未改变');
    await loadWorkshop(false);
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error));
  }
}


export function exportSnapshot() {
  if (!state.outcome) {
    toast('还没有可导出的检索快照');
    return;
  }
  const payload = {
    schema: 'gswiki.browser-export.v1',
    exported_at: new Date().toISOString(),
    query: state.query,
    operations: state.operations,
    scene: state.scene,
    selected: state.detail ? { detail: state.detail, evidence: state.evidence } : null,
  };
  const url = URL.createObjectURL(new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json' }));
  download(`gswiki-${state.outcome.operation_id}.json`, url);
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  toast('检索、场景与证据快照已导出');
}
