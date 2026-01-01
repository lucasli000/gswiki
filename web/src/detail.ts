//! 知识详情：选中对象后的摘要溯源、关系、证据链与审计面板。

import { state, element, previewText, plainText, toast, hooks, KIND_NAMES, shortId, renderer, showDrawer } from './state';
import { api } from './api';
import { renderMarkdown, anchorFor } from './markdown';
import type { CanonicalDetail, EvidenceChain, SummaryDraft } from './types';

export async function renderSummaryProvenance(detail: CanonicalDetail, sequence: number) {
  const current = detail.payload.summary ?? detail.payload.description ?? detail.payload.claim_text ?? '';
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
  renderer?.selectSplat(id);
  hooks.renderResults();
  showDrawer('inspector');
  element('detail-title').textContent = '正在读取…';
  element('detail-id').textContent = id;
  element('detail-summary').textContent = '';
  element('summary-draft').classList.add('hidden');
  element('summary-provenance').textContent = 'Canonical 当前修订 · 非实时生成';
  try {
    const [detail, evidence] = await Promise.all([
      api<CanonicalDetail>(`/canonical/${encodeURIComponent(id)}`),
      api<EvidenceChain[]>(`/evidence/${encodeURIComponent(id)}`),
    ]);
    if (sequence !== state.selectionSequence) return;
    state.detail = detail;
    state.evidence = evidence;
    element('detail-kind').textContent = KIND_NAMES[detail.kind] ?? detail.kind;
    element('detail-title').textContent =
      detail.payload.name ??
      firstMeaningfulLine(detail.payload.claim_text) ??
      detail.payload.relation?.predicate_id ??
      KIND_NAMES[detail.kind] ??
      '未命名对象';
    element('detail-id').textContent = id;
    element('detail-summary').textContent =
      detail.payload.summary ??
      detail.payload.description ??
      previewText(detail.payload.claim_text ?? '') ??
      '该知识对象没有文本摘要。';
    void renderSummaryProvenance(detail, sequence);
    element('detail-state').textContent = detail.state;
    element('detail-revision').textContent = `v${detail.revision_no}`;
    element('detail-snapshot').textContent = state.outcome?.snapshot_id ?? '—';
    renderRelations(detail);
    renderEvidence(evidence);
    void probeDocumentMapping(id, sequence);
    switchTab('overview');
  } catch (error) {
    if (sequence !== state.selectionSequence) return;
    element('detail-title').textContent = '读取失败';
    element('detail-summary').textContent = error instanceof Error ? error.message : String(error);
  }
}

/** Reveal "read in document" only when this knowledge object maps to a section. */
/// First non-empty line of a block of text, used when a payload has no title.
export function firstMeaningfulLine(value: string | undefined): string | null {
  if (!value) return null;
  const line = value
    .split('\n')
    .map((entry) => plainText(entry))
    .find((entry) => entry.length > 0);
  return line ? (line.length > 80 ? `${line.slice(0, 80)}…` : line) : null;
}

export async function probeDocumentMapping(knowledgeId: string, sequence: number) {
  const button = element('detail-read-source');
  button.classList.add('hidden');
  try {
    const mapping = await api<{ document_id: string; section_index: number }>(
      `/knowledge/${encodeURIComponent(knowledgeId)}/document`,
    );
    if (sequence !== state.selectionSequence) return;
    button.classList.remove('hidden');
    button.onclick = () => {
      void hooks.openDocument(mapping.document_id).then(() => {
        const heading = element('reader-sections').querySelectorAll('h2.section-anchor')[mapping.section_index];
        heading?.scrollIntoView({ behavior: 'smooth', block: 'start' });
      });
    };
  } catch {
    // Not every knowledge object came from a document chunk; hiding is correct.
  }
}

export function renderRelations(detail: CanonicalDetail) {
  const container = element('detail-relations');
  container.replaceChildren();
  const participants = detail.payload.relation?.participants ?? [];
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
    target.textContent = participant.target.id ?? participant.target.value ?? '未知参与者';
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
    empty.textContent = '当前修订尚未绑定证据记录；这不等于断言已被证伪。';
    container.append(empty);
    return;
  }
  chains.forEach((chain) => {
    const group = document.createElement('section');
    group.className = 'evidence-group';
    const heading = document.createElement('h3');
    heading.textContent = `${chain.effect} · ${chain.evidence.length}`;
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
