//! 知识详情：选中对象后的摘要溯源、关系、证据链与审计面板。

import { state, element, previewText, plainText, hooks, KIND_NAMES, renderer, showDrawer } from './state';
import { api, ApiError } from './api';
import { renderMarkdown, anchorFor } from './markdown';
import { groundingLabel, lifecycleLabel, recallStatusLabel, validityLabel, rankExplanation, sourceMissingReason } from './present';
import { payloadBody } from './payload';
import type { CanonicalDetail, EvidenceChain, SummaryDraft } from './types';

// [修改内容→影响范围→验证方式] 详情展示生命周期/有效期/召回/重定向与6行排名解释；来源定位
// 404 显示原因并保留禁用按钮；不绑定 onclick（click 仅由 main.ts 监听一次，调用 locateInDocument）。
// 验证：layout-search.test.mjs 与 tsc --noEmit。

export function evidenceEffectLabel(effect: string): string {
  switch (effect) {
    case 'supports':
    case 'support':
      return '支持（存在支持性证据）';
    case 'refutes':
    case 'refute':
      return '反驳（证据与结论相反）';
    case 'conflicts':
    case 'conflict':
      return '存在冲突';
    case 'confirmed':
    case 'user_confirmed':
      return '用户确认（不等同独立交叉核验）';
    case 'context':
    case 'mentions':
      return '背景提及（不直接证明结论）';
    default:
      return effect || '未注明作用';
  }
}

export function renderRankExplanation(detail: CanonicalDetail): void {
  const container = element('rank-explanation');
  container.replaceChildren();
  const item = state.items.find((entry) => entry.knowledge_id === state.selectedId || entry.knowledge_id === detail.knowledge_id);
  const usability = item?.usability ?? detail.usability;
  const rows = rankExplanation({
    directRelevance: item?.direct_relevance,
    matchRoutes: item?.match_routes,
    grounding: item?.grounding ?? detail.grounding,
    usability: usability === undefined || usability === null ? null : String(usability),
    validity: detail.validity ?? 'unknown',
    memoryKind: KIND_NAMES[detail.kind] ?? detail.kind,
  });
  for (const row of rows) {
    const line = document.createElement('div');
    line.className = 'rank-row';
    const label = document.createElement('b');
    label.textContent = row.label;
    const value = document.createElement('span');
    value.textContent = row.value;
    line.append(label, value);
    container.append(line);
  }
}

export async function renderSummaryProvenance(detail: CanonicalDetail, sequence: number) {
  const body = payloadBody(detail);
  const current: string = body.summary ?? body.description ?? body.claim_text ?? '';
  const draftBox = element('summary-draft');
  draftBox.classList.add('hidden');
  element('summary-provenance').textContent = 'Canonical 当前修订 · 非实时生成';
  if (current.trim().length >= 8 || detail.kind === 'assertion') return;
  element('summary-provenance').textContent = '当前修订缺少摘要 · 正在生成只读抽取草稿';
  try {
    const draft = await api<SummaryDraft>(`/workshop/summaries/${encodeURIComponent(detail.knowledge_id)}/draft`);
    if (sequence !== state.selectionSequence || draft.status !== 'ready') {
      if (sequence === state.selectionSequence) element('summary-provenance').textContent = '当前修订缺少摘要 · 可用原文或证据不足';
      return;
    }
    element('summary-draft-text').textContent = draft.draft;
    draftBox.classList.remove('hidden');
    element('summary-provenance').textContent = `${draft.method} · 自动抽取，不调用模型，不写入知识库`;
  } catch (error) {
    if (sequence === state.selectionSequence) {
      element('summary-provenance').textContent = error instanceof Error ? error.message : String(error);
    }
  }
}

export async function selectKnowledge(id: string) {
  const sequence = ++state.selectionSequence;
  state.selectedId = id;
  for (const panelId of ['governance-detail-panel', 'changeset-panel']) {
    const panel = document.getElementById(panelId);
    if (panel) {
      panel.classList.add('hidden');
      panel.hidden = true;
    }
  }
  renderer?.selectSplat(id);
  hooks.renderResults();
  showDrawer('inspector');
  element('inspector-drawer').classList.remove('hidden');
  element('detail-title').textContent = '正在读取…';
  element('detail-id').textContent = id;
  element('detail-summary').textContent = '';
  element('summary-draft').classList.add('hidden');
  element('summary-provenance').textContent = 'Canonical 当前修订 · 非实时生成';
  try {
    const scope = state.memoryScope;
    const canonicalPath = scope
      ? `/canonical/${encodeURIComponent(id)}?scope_type=${encodeURIComponent(scope.scope_type)}&scope_id=${encodeURIComponent(scope.scope_type === 'global' ? '' : (scope.scope_id ?? ''))}`
      : `/canonical/${encodeURIComponent(id)}`;
    const [detail, evidence] = await Promise.all([
      api<CanonicalDetail>(canonicalPath),
      api<EvidenceChain[]>(`/evidence/${encodeURIComponent(id)}`),
    ]);
    if (sequence !== state.selectionSequence) return;
    state.detail = detail;
    state.evidence = evidence;
    const body = payloadBody(detail);
    const matchedItem = state.items.find((entry) => entry.knowledge_id === id || entry.knowledge_id === detail.knowledge_id);
    element('detail-kind').textContent = KIND_NAMES[detail.kind] ?? detail.kind;
    element('detail-title').textContent =
      body.name ??
      matchedItem?.title ??
      firstMeaningfulLine(stripBreadcrumbLine(body.claim_text)) ??
      body.relation?.predicate_id ??
      KIND_NAMES[detail.kind] ??
      '未命名对象';
    element('detail-id').textContent = id;
    element('detail-summary').textContent =
      body.summary ??
      body.description ??
      (previewText(stripBreadcrumbLine(body.claim_text)) || '该知识对象没有文本摘要。');
    void renderSummaryProvenance(detail, sequence);
    element('detail-state').textContent = lifecycleLabel(detail.state);
    element('detail-revision').textContent = `v${detail.revision_no}${detail.head_revision ? ` · ${detail.head_revision.slice(0, 12)}` : ''}`;
    element('detail-snapshot').textContent = state.outcome?.snapshot_id ?? '—';
    element('detail-validity').textContent = `有效期：${validityLabel(detail.validity ?? 'unknown')}`;
    const recallStatus = detail.recall_status ?? matchedItem?.recall_status ?? detail.signal?.recall_status ?? null;
    element('detail-recall-status').textContent = `召回：${recallStatusLabel(recallStatus)}`;
    const identityNote = element('detail-identity-note');
    if (detail.identity?.redirected) {
      identityNote.textContent = `身份已重定向：${detail.identity.requested ?? id} → ${detail.identity.resolved ?? detail.knowledge_id}（已合并对象仍指向当前身份）`;
      identityNote.classList.remove('hidden');
    } else {
      identityNote.classList.add('hidden');
      identityNote.textContent = '';
    }
    renderRankExplanation(detail);
    renderRelations(detail);
    renderEvidence(evidence);
    void probeDocumentMapping(detail.identity?.redirected && detail.identity.resolved ? detail.identity.resolved : id, sequence);
    switchTab('overview');
  } catch (error) {
    if (sequence !== state.selectionSequence) return;
    element('detail-title').textContent = '读取失败';
    element('detail-summary').textContent = error instanceof Error ? error.message : String(error);
  }
}

/// First non-empty line of a block of text, used when a payload has no title.
export function firstMeaningfulLine(value: string | undefined): string | null {
  if (!value) return null;
  const line = value
    .split('\n')
    .map((entry) => plainText(entry))
    .find((entry) => entry.length > 0);
  return line ? (line.length > 80 ? `${line.slice(0, 80)}…` : line) : null;
}

export function stripBreadcrumbLine(value: string | undefined): string {
  if (!value) return '';
  const lines = value.split('\n');
  const firstIndex = lines.findIndex((line) => line.trim().length > 0);
  if (firstIndex >= 0 && /^\s*\[[^\]\n]+>[^\]\n]+\]\s*$/.test(lines[firstIndex])) {
    lines.splice(firstIndex, 1);
  }
  return lines.join('\n').trim();
}

type SourceMapping = { document_id: string; section_index: number };
const sourceMappingCache = new Map<string, SourceMapping | null>();
const sourceMappingInflight = new Map<string, Promise<SourceMapping | null>>();

function applySourceMapping(sequence: number, mapping: SourceMapping | null, errorStatus?: number): void {
  if (sequence !== state.selectionSequence) return;
  const button = element<HTMLButtonElement>('detail-read-source');
  const note = element('detail-source-note');
  button.classList.remove('hidden');
  if (mapping) {
    button.disabled = false;
    button.dataset.documentId = mapping.document_id;
    note.textContent = '点击“在文档中阅读”将在中央阅读区打开对应章节。';
  } else {
    button.disabled = true;
    delete button.dataset.documentId;
    note.textContent = sourceMissingReason(errorStatus ?? 404);
  }
}

export async function probeDocumentMapping(knowledgeId: string, sequence: number) {
  const button = element<HTMLButtonElement>('detail-read-source');
  const note = element('detail-source-note');
  if (sourceMappingCache.has(knowledgeId)) {
    applySourceMapping(sequence, sourceMappingCache.get(knowledgeId) ?? null);
    return;
  }
  button.classList.remove('hidden');
  button.disabled = true;
  note.textContent = '正在查找原文映射…';
  let pending = sourceMappingInflight.get(knowledgeId);
  if (!pending) {
    pending = api<SourceMapping>(`/knowledge/${encodeURIComponent(knowledgeId)}/document`)
      .catch((error) => {
        const status = error instanceof ApiError ? error.status : (error as { status?: number } | null)?.status;
        if (status === 404) {
          sourceMappingCache.set(knowledgeId, null);
          return null;
        }
        throw error;
      })
      .finally(() => {
        sourceMappingInflight.delete(knowledgeId);
      });
    if (sourceMappingCache.size > 64) {
      const oldest = sourceMappingCache.keys().next().value;
      if (oldest !== undefined) sourceMappingCache.delete(oldest);
    }
    sourceMappingInflight.set(knowledgeId, pending);
  }
  try {
    const mapping = await pending;
    if (mapping) sourceMappingCache.set(knowledgeId, mapping);
    applySourceMapping(sequence, mapping);
  } catch (error) {
    if (sequence !== state.selectionSequence) return;
    const status = error instanceof ApiError ? error.status : (error as { status?: number } | null)?.status;
    applySourceMapping(sequence, null, status ?? 500);
  }
}

export function renderRelations(detail: CanonicalDetail) {
  const container = element('detail-relations');
  container.replaceChildren();
  const participants = (payloadBody(detail).relation?.participants ?? []) as Array<{
    role_id: string;
    target: string | { target?: string; id?: string; value?: string };
  }>;
  if (participants.length === 0) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '该对象本身不是 Relation；它与他人的关系不会被虚构在详情中。';
    container.append(empty);
    return;
  }
  participants.forEach((participant) => {
    const node = document.createElement('div');
    node.className = 'relation-item';
    const role = document.createElement('b');
    role.textContent = participant.role_id;
    const target = document.createElement('span');
    const targetValue = typeof participant.target === 'string'
      ? participant.target
      : (participant.target?.id ?? participant.target?.value ?? participant.target?.target);
    target.textContent = targetValue ?? '未知参与者';
    node.append(role, target);
    container.append(node);
  });
}

export function renderEvidence(chains: EvidenceChain[]) {
  const container = element('evidence-list');
  container.replaceChildren();
  const count = chains.reduce((sum, chain) => sum + chain.evidence.length, 0);
  element('evidence-count').textContent = String(count);
  if (count === 0) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = `${groundingLabel('unsupported')}：当前修订尚未绑定证据记录；这不等于断言已被证伪。`;
    container.append(empty);
    return;
  }
  chains.forEach((chain) => {
    const group = document.createElement('section');
    group.className = 'evidence-group';
    const heading = document.createElement('h3');
    heading.textContent = `${evidenceEffectLabel(chain.effect)} · ${chain.evidence.length} 条`;
    group.append(heading);
    chain.evidence.forEach((record) => {
      const card = document.createElement('article');
      card.className = 'evidence-card';
      const excerpt = document.createElement('p');
      excerpt.textContent = record.excerpt || '该证据没有摘录文本。';
      const source = document.createElement('code');
      source.textContent = `${record.connector} · ${record.external_id} · ${record.locator}`;
      const hash = document.createElement('small');
      hash.textContent = record.content_hash;
      card.append(excerpt, source, hash);
      group.append(card);
    });
    container.append(group);
  });
}

export function switchTab(tab: string) {
  document.querySelectorAll<HTMLButtonElement>('[data-tab]').forEach((button) => button.classList.toggle('active', button.dataset.tab === tab));
  ['overview', 'evidence'].forEach((name) => element(`tab-${name}`).classList.toggle('hidden', name !== tab));
}

export function renderAudit() {
  const outcome = state.outcome;
  element('audit-status').textContent = outcome?.audit_status ?? '未开始';
  element('audit-operation').textContent = outcome?.operation_id ?? '—';
  element('audit-snapshot').textContent = outcome?.snapshot_id ?? '—';
  element('audit-root').textContent = outcome?.candidate_root.hash ?? '—';
  const container = element('trace-list');
  container.replaceChildren();
  if (!outcome) {
    const empty = document.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '完成一次检索后，这里会显示全候选、融合与分页的可观察执行轨迹。';
    container.append(empty);
    return;
  }
  outcome.trace.stages.forEach((stage) => {
    const node = document.createElement('div');
    node.className = 'trace-step';
    const dot = document.createElement('i');
    const title = document.createElement('b');
    title.textContent = stage.stage;
    const count = document.createElement('span');
    count.textContent = `${stage.output_count} 输出`;
    const detail = document.createElement('small');
    detail.textContent = `输入 ${stage.input_count} · 拒绝 ${stage.rejected_count}${stage.artifact_hash ? ` · ${stage.artifact_hash}` : ''}`;
    node.append(dot, title, count, detail);
    container.append(node);
  });
}


hooks.selectKnowledge = (id) => void selectKnowledge(id);
hooks.renderAudit = () => renderAudit();
