/**
 * [修改内容→影响范围→验证方式] 待审核提案列表、两端对象与摘要 diff、质量门、草稿保留与显式发布/驳回；
 * 只写 #workbench-proposal-list、#governance-detail-panel、#changeset-panel 与 reviewDrafts；
 * 验证：workbench-features.test.mjs + tsc --noEmit。无定时器或全局订阅（事件绑定在 features 统一清理）。
 */
import { lineDiff } from './present';
import { canonicalSummaryText, knowledgeIdString, emitSelectKnowledge } from './review-panel';
import { payloadBody } from './payload';
import type { ApiCall, PostJsonCall } from './review-panel';

export interface GovernanceStateLike {
  reviewDrafts?: Record<string, string>;
  selectedId?: string | null;
  query?: string;
}

export interface GovernanceDeps {
  api: ApiCall;
  postJson: PostJsonCall;
  state: GovernanceStateLike;
  document?: Document;
  confirm?: (message: string) => boolean;
  selectKnowledge?: (id: string) => void;
  currentActor?: string | null;
}

export function normalizeProposals(raw: any): any[] {
  if (Array.isArray(raw)) return raw;
  if (raw && Array.isArray(raw.items)) return raw.items;
  return [];
}

export function getReviewDraft(state: GovernanceStateLike, proposalId: string): string {
  return state.reviewDrafts?.[proposalId] ?? '';
}

export function setReviewDraft(
  state: GovernanceStateLike,
  proposalId: string,
  value: string,
): void {
  if (!state.reviewDrafts) state.reviewDrafts = {};
  state.reviewDrafts[proposalId] = value;
}

export function governanceGate(
  proposal: any,
  currentActor?: string | null,
): { canPublish: boolean; reason: string } {
  const errors = Array.isArray(proposal?.validation_errors)
    ? proposal.validation_errors.filter((item: unknown) => String(item ?? '').trim()).map(String)
    : [];
  if (errors.length > 0) {
    return { canPublish: false, reason: `质量门未通过，发布已禁用：${errors.join('；')}` };
  }
  if (proposal?.status && proposal.status !== 'proposed') {
    return { canPublish: false, reason: `当前提案状态为 ${proposal.status}，不能按待审核提案发布` };
  }
  const author = typeof proposal?.actor === 'string' ? proposal.actor.trim() : '';
  if (currentActor && author && currentActor === author) {
    return {
      canPublish: false,
      reason: `作者与审核者需分离：当前审核者 ${currentActor} 也是本提案作者，发布已禁用`,
    };
  }
  return { canPublish: true, reason: '质量门校验通过，可显式确认发布' };
}

export function actorFromSession(raw: any): string | null {
  for (const candidate of [raw?.actor, raw?.principal, raw?.user]) {
    if (typeof candidate === 'string' && candidate.trim()) return candidate.trim();
    if (candidate && typeof candidate.actor === 'string' && candidate.actor.trim()) {
      return candidate.actor.trim();
    }
  }
  if (raw?.authenticated && typeof raw?.token_id === 'string' && raw.token_id.trim()) {
    return `remote:${raw.token_id.trim()}`;
  }
  return null;
}

export async function fetchCurrentActor(
  api: (path: string) => Promise<any>,
): Promise<string | null> {
  try {
    return actorFromSession(await api('/session'));
  } catch {
    return null;
  }
}

export function applyGovernanceGate(
  button: { disabled: boolean },
  proposal: any,
  currentActor?: string | null,
): { canPublish: boolean; reason: string } {
  const gate = governanceGate(proposal, currentActor);
  button.disabled = !gate.canPublish;
  return gate;
}

export function buildProposalSummaryDiff(current: string, proposed: string) {
  return lineDiff(current ?? '', proposed ?? '');
}

export function proposalEndpointIds(proposal: any): {
  subjectId: string;
  objectId: string;
  targetId: string;
} {
  const payload = proposal?.payload ?? {};
  return {
    subjectId: String(payload.subject_id ?? proposal?.subject_id ?? ''),
    objectId: String(payload.object_id ?? proposal?.object_id ?? ''),
    targetId: String(payload.knowledge_id ?? proposal?.knowledge_id ?? ''),
  };
}

export function proposalRiskText(kind: string): string {
  switch (kind) {
    case 'merge':
      return '合并风险提示：会改变知识归并方向与重定向关系。操作写入审计日志、不会物理删除原始证据；发布后可通过审计记录与原 ID 重定向追溯。';
    case 'prune':
      return '清理风险提示：会将对象移出或撤回当前默认投影，影响检索可见性。操作写入审计日志、不会物理删除原始证据；可从审计与历史修订追溯。';
    default:
      return '发布说明：发布前请核对两端对象、证据与质量门；发布结果与 changeset 会保留在审计记录中。';
  }
}

function objectTitle(detail: any, fallbackId: string): string {
  const payload = payloadBody(detail);
  const summary = canonicalSummaryText(detail);
  return (
    detail?.title ||
    payload.name ||
    (summary && !summary.startsWith('（') ? summary.split('\n')[0].slice(0, 80) : '') ||
    fallbackId
  );
}

function objectSummary(detail: any): string {
  if (!detail) return '（对象内容未读取）';
  return canonicalSummaryText(detail);
}

function currentSummaryFromObject(detail: any, proposal: any): string {
  const payload = payloadBody(detail);
  if (typeof payload.summary === 'string') return payload.summary;
  if (typeof detail?.summary === 'string') return detail.summary;
  if (typeof proposal?.payload?.current_summary === 'string') return proposal.payload.current_summary;
  return '';
}

let govDeps: GovernanceDeps | null = null;
let proposalsCache: any[] = [];
let activeProposalId: string | null = null;
let openSequence = 0;

function docOf(deps: { document?: Document }): Document {
  return deps.document ?? document;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

type DetailTabKey = 'overview' | 'evidence';
const preferredDetailTab = new WeakMap<object, DetailTabKey>();

function rememberAndHideDetailTabs(doc: Document): DetailTabKey {
  const overview = doc.getElementById('tab-overview');
  const evidence = doc.getElementById('tab-evidence');
  let active: DetailTabKey = preferredDetailTab.get(doc) ?? 'overview';
  if (overview && !overview.classList.contains('hidden')) active = 'overview';
  else if (evidence && !evidence.classList.contains('hidden')) active = 'evidence';
  preferredDetailTab.set(doc, active);
  overview?.classList.add('hidden');
  evidence?.classList.add('hidden');
  return active;
}

export function hideGovernancePanels(doc?: Document): void {
  const activeDoc = doc ?? document;
  activeDoc.getElementById('governance-detail-panel')?.classList.add('hidden');
  activeDoc.getElementById('changeset-panel')?.classList.add('hidden');
}

function restoreDetailTab(doc: Document): void {
  const active = preferredDetailTab.get(doc) ?? 'overview';
  hideGovernancePanels(doc);
  doc.getElementById('tab-overview')?.classList.toggle('hidden', active !== 'overview');
  doc.getElementById('tab-evidence')?.classList.toggle('hidden', active !== 'evidence');
}

function createBackButton(doc: Document, label = '返回知识详情'): HTMLButtonElement {
  const button = doc.createElement('button');
  button.type = 'button';
  button.className = 'governance-back-button';
  button.textContent = label;
  button.onclick = () => restoreDetailTab(doc);
  return button;
}

export function renderChangesetPanel(doc: Document, result: any, message: string): void {
  const container = doc.getElementById('changeset-panel');
  if (!container) return;
  rememberAndHideDetailTabs(doc);
  doc.getElementById('governance-detail-panel')?.classList.add('hidden');

  const inner = result?.result ?? result ?? {};
  const summary: Record<string, unknown> = {};
  if (inner && typeof inner === 'object') {
    for (const key of ['changeset_id', 'status', 'command_id', 'committed', 'object_count']) {
      if (inner[key] !== undefined) summary[key] = inner[key];
    }
    const objects = Array.isArray(inner.objects)
      ? inner.objects
      : Array.isArray(inner.head_revisions)
        ? inner.head_revisions
        : Array.isArray(inner.knowledge_ids)
          ? inner.knowledge_ids
          : null;
    if (summary.object_count === undefined && objects) summary.object_count = objects.length;
    if (Object.keys(summary).length === 0) summary.result = inner;
  } else {
    summary.result = inner;
  }

  container.replaceChildren();
  container.append(createBackButton(doc, '返回详情'));
  const heading = doc.createElement('h4');
  heading.textContent = message;
  const pre = doc.createElement('pre');
  pre.className = 'changeset-json';
  pre.textContent = JSON.stringify(summary, null, 2);
  container.append(heading, pre);
  container.classList.remove('hidden');
}

function renderProposalList(): void {
  if (!govDeps) return;
  const doc = docOf(govDeps);
  const container = doc.getElementById('workbench-proposal-list');
  if (!container) return;
  container.replaceChildren();
  if (proposalsCache.length === 0) {
    const empty = doc.createElement('p');
    empty.className = 'empty-note';
    empty.textContent = '当前没有待审核提案（status=proposed）。';
    container.append(empty);
    return;
  }
  for (const proposal of proposalsCache) {
    const id = String(proposal.proposal_id ?? '');
    const card = doc.createElement('article');
    card.className = 'proposal-card workbench-proposal-card';
    card.dataset.proposalId = id;
    if (id === activeProposalId) card.classList.add('active');

    const meta = doc.createElement('div');
    meta.className = 'proposal-top';
    meta.textContent = `${proposal.kind} · ${proposal.status} · ${proposal.dataset_split}`;
    const summary = doc.createElement('p');
    summary.textContent = proposal.payload?.rationale || proposal.payload?.summary || '模型未提供理由。';
    if (summary.textContent.length > 120) summary.textContent = `${summary.textContent.slice(0, 120)}…`;

    const openButton = doc.createElement('button');
    openButton.type = 'button';
    openButton.className = 'proposal-open-button';
    openButton.textContent = '查看证据与 diff';
    openButton.onclick = () => void openGovernanceProposal(id, govDeps!);
    card.append(meta, summary, openButton);
    card.onclick = (event) => {
      if (event.target !== openButton) void openGovernanceProposal(id, govDeps!);
    };
    container.append(card);
  }
}

export async function refreshGovernancePanel(deps?: GovernanceDeps): Promise<void> {
  const activeDeps = deps ?? govDeps;
  if (!activeDeps) return;
  govDeps = activeDeps;
  try {
    const raw = await activeDeps.api('/workshop/proposals?status=proposed&limit=50');
    proposalsCache = normalizeProposals(raw);
    renderProposalList();
  } catch (error) {
    const doc = docOf(activeDeps);
    const container = doc.getElementById('workbench-proposal-list');
    if (container) {
      container.replaceChildren();
      const note = doc.createElement('p');
      note.className = 'empty-note proposal-load-error';
      note.textContent = `待审核提案加载失败：${errorText(error)}`;
      container.append(note);
    }
  }
}

export function mountGovernancePanel(deps: GovernanceDeps): void {
  govDeps = deps;
  renderProposalList();
}

function renderEndpointBlock(
  doc: Document,
  label: string,
  entry: { id: string; detail?: any; error?: string },
): HTMLElement {
  const section = doc.createElement('section');
  section.className = 'governance-endpoint';
  const heading = doc.createElement('h4');
  heading.textContent = label;
  section.append(heading);
  if (entry.error) {
    const errorNode = doc.createElement('p');
    errorNode.className = 'proposal-errors';
    errorNode.textContent = `读取失败：${entry.error}`;
    section.append(errorNode);
    return section;
  }
  const title = doc.createElement('strong');
  title.textContent = `${objectTitle(entry.detail, entry.id)}（${entry.id}）`;
  const body = doc.createElement('p');
  body.textContent = objectSummary(entry.detail);
  section.append(title, body);
  return section;
}

interface EvidenceExcerptView {
  text: string;
  locator: string;
  source: string;
}

function normalizeEvidenceExcerpts(raw: any): EvidenceExcerptView[] {
  const top = Array.isArray(raw)
    ? raw
    : Array.isArray(raw?.items)
      ? raw.items
      : Array.isArray(raw?.chains)
        ? raw.chains
        : Array.isArray(raw?.evidence)
          ? raw.evidence
          : [];
  const records: any[] = [];
  for (const entry of top) {
    if (Array.isArray(entry?.evidence)) {
      for (const record of entry.evidence) {
        records.push({ ...record, source: record?.source ?? entry?.source ?? entry?.source_id });
      }
    } else {
      records.push(entry);
    }
  }
  const out: EvidenceExcerptView[] = [];
  for (const item of records) {
    const text = String(item?.excerpt ?? item?.content ?? '').trim();
    if (!text) continue;
    out.push({
      text,
      locator: String(item?.locator ?? item?.location ?? '').trim(),
      source: String(item?.source ?? item?.source_id ?? item?.external_id ?? item?.connector ?? '').trim(),
    });
    if (out.length >= 3) break;
  }
  return out;
}

function renderEvidenceSection(
  doc: Document,
  proposal: any,
  entries: EvidenceExcerptView[],
  error?: string,
): HTMLElement {
  const evidenceIds = Array.isArray(proposal?.evidence_ids) ? proposal.evidence_ids.map(String) : [];
  const section = doc.createElement('section');
  section.className = 'governance-evidence';
  const title = doc.createElement('h4');
  title.textContent = `证据原文（evidence_ids：${evidenceIds.length} 条）`;
  const idsLine = doc.createElement('p');
  idsLine.className = 'governance-evidence-ids';
  idsLine.textContent = evidenceIds.length
    ? `证据 ID：${evidenceIds.join('、')}`
    : '证据 ID：提案未列出 evidence_ids';
  section.append(title, idsLine);
  if (error) {
    const failure = doc.createElement('p');
    failure.className = 'governance-evidence-error proposal-errors';
    failure.textContent = `证据原文读取失败：${error}`;
    section.append(failure);
    return section;
  }
  if (entries.length === 0) {
    const empty = doc.createElement('p');
    empty.textContent = '目标对象暂未返回可展示的证据原文条目。';
    section.append(empty);
    return section;
  }
  const list = doc.createElement('ul');
  for (const entry of entries) {
    const item = doc.createElement('li');
    const meta = [entry.locator && `位置：${entry.locator}`, entry.source && `来源：${entry.source}`]
      .filter(Boolean)
      .join(' · ');
    item.textContent = `${entry.text}${meta ? `（${meta}）` : ''}`;
    list.append(item);
  }
  section.append(list);
  return section;
}

export async function openGovernanceProposal(
  proposalId: string,
  deps?: GovernanceDeps,
): Promise<void> {
  const activeDeps = deps ?? govDeps;
  if (!activeDeps) return;
  govDeps = activeDeps;
  activeProposalId = proposalId;
  const sequence = ++openSequence;
  renderProposalList();

  const doc = docOf(activeDeps);
  const panel = doc.getElementById('governance-detail-panel');
  if (!panel) return;
  rememberAndHideDetailTabs(doc);
  doc.getElementById('changeset-panel')?.classList.add('hidden');
  panel.classList.remove('hidden');
  const loading = doc.createElement('p');
  loading.className = 'governance-loading';
  loading.textContent = `正在加载提案 ${proposalId} 及两端对象…`;
  panel.replaceChildren(createBackButton(doc), loading);
  if (typeof panel.scrollIntoView === 'function') {
    panel.scrollIntoView({ block: 'nearest' });
  }

  const proposal = proposalsCache.find((item) => String(item.proposal_id) === proposalId);
  if (!proposal) {
    loading.textContent = `未在待审核列表找到提案 ${proposalId}，请点击刷新后再试。`;
    return;
  }

  const currentActor =
    activeDeps.currentActor !== undefined
      ? activeDeps.currentActor
      : await fetchCurrentActor(activeDeps.api);
  if (sequence !== openSequence || activeProposalId !== proposalId) return;

  const ids = proposalEndpointIds(proposal);
  const fetchIds = Array.from(
    new Set([ids.subjectId, ids.objectId, ids.targetId].filter((value) => value.trim().length > 0)),
  );
  const evidenceTarget = String(
    proposal.subject_id ?? proposal.payload?.subject_id ??
      proposal.object_id ?? proposal.payload?.object_id ??
      ids.targetId ?? '',
  );
  const evidencePromise = (async () => {
    if (!evidenceTarget) return { entries: [] as EvidenceExcerptView[] };
    try {
      const raw = await activeDeps.api(`/evidence/${encodeURIComponent(evidenceTarget)}`);
      return { entries: normalizeEvidenceExcerpts(raw) };
    } catch (error) {
      return { entries: [] as EvidenceExcerptView[], error: errorText(error) };
    }
  })();
  const fetched = await Promise.all(
    fetchIds.map(async (id) => {
      try {
        return { id, detail: await activeDeps.api(`/canonical/${encodeURIComponent(id)}`) };
      } catch (error) {
        return { id, error: errorText(error) };
      }
    }),
  );
  const evidenceResult = await evidencePromise;
  if (sequence !== openSequence || activeProposalId !== proposalId) return;

  const byId = new Map(fetched.map((entry) => [entry.id, entry]));
  panel.replaceChildren(createBackButton(doc));

  const heading = doc.createElement('h3');
  heading.textContent = `${proposal.kind} · ${proposal.status} · ${proposal.dataset_split}`;
  panel.append(heading);

  if (ids.subjectId) {
    panel.append(renderEndpointBlock(doc, '主体（subject）', byId.get(ids.subjectId) ?? { id: ids.subjectId }));
  }
  if (ids.objectId) {
    panel.append(renderEndpointBlock(doc, '客体（object）', byId.get(ids.objectId) ?? { id: ids.objectId }));
  }
  if (ids.targetId && !ids.subjectId) {
    panel.append(renderEndpointBlock(doc, '摘要目标对象', byId.get(ids.targetId) ?? { id: ids.targetId }));
  }
  panel.append(renderEvidenceSection(doc, proposal, evidenceResult.entries, evidenceResult.error));

  const rationale = doc.createElement('p');
  rationale.className = 'proposal-rationale';
  rationale.textContent = `提案理由：${proposal.payload?.rationale ?? '未提供'}`;
  panel.append(rationale);

  const proposedSummary = String(proposal.payload?.summary ?? proposal.summary ?? '');
  if (proposedSummary) {
    const subjectEntry = byId.get(ids.subjectId || ids.targetId);
    const currentSummary = currentSummaryFromObject(subjectEntry?.detail, proposal);
    const currentTitle = doc.createElement('h4');
    currentTitle.textContent = '当前摘要';
    const currentBody = doc.createElement('pre');
    currentBody.className = 'current-summary';
    currentBody.textContent = currentSummary || '（当前摘要为空）';

    const proposedTitle = doc.createElement('h4');
    proposedTitle.textContent = '拟议摘要（proposal.summary）';
    const proposedBody = doc.createElement('pre');
    proposedBody.className = 'proposed-summary';
    proposedBody.textContent = proposedSummary;

    const diffTitle = doc.createElement('h4');
    diffTitle.textContent = '按行差异（lineDiff）';
    const diffBox = doc.createElement('div');
    diffBox.className = 'proposal-diff';
    for (const row of buildProposalSummaryDiff(currentSummary, proposedSummary)) {
      const line = doc.createElement('div');
      line.className = `diff-line diff-${row.type}`;
      line.dataset.diffType = row.type;
      line.textContent = `${row.type === 'added' ? '+ ' : row.type === 'removed' ? '- ' : '  '}${row.text}`;
      diffBox.append(line);
    }
    panel.append(currentTitle, currentBody, proposedTitle, proposedBody, diffTitle, diffBox);
  }

  const validationSection = doc.createElement('section');
  validationSection.className = 'validation-errors governance-gate-panel';
  const validationTitle = doc.createElement('h4');
  validationTitle.textContent = 'validation_errors（质量门常驻信息）';
  validationSection.append(validationTitle);
  const validationList = doc.createElement('ul');
  const errors = Array.isArray(proposal.validation_errors) ? proposal.validation_errors : [];
  if (errors.length === 0) {
    const item = doc.createElement('li');
    item.textContent = '无 validation_errors';
    validationList.append(item);
  } else {
    for (const error of errors) {
      const item = doc.createElement('li');
      item.textContent = String(error);
      validationList.append(item);
    }
  }
  validationSection.append(validationList);
  panel.append(validationSection);

  const quality = proposal.quality ?? {};
  const qualityNote = doc.createElement('p');
  qualityNote.className = 'proposal-quality-gate';
  qualityNote.textContent =
    `质量门：score=${quality.score ?? '未提供'} · 证据 ${quality.evidence_count ?? '未提供'} · ` +
    `独立来源 ${quality.independent_sources ?? '未提供'} · 模型置信 ${quality.model_confidence ?? '未提供'} · ` +
    `dataset_split=${proposal.dataset_split ?? '未提供'} · status=${proposal.status ?? '未提供'}`;
  panel.append(qualityNote);

  const risk = doc.createElement('p');
  risk.className = 'proposal-risk-note';
  risk.textContent = proposalRiskText(proposal.kind);
  panel.append(risk);

  const draftLabel = doc.createElement('label');
  draftLabel.textContent = '审核意见（自动保存在当前页面草稿，切换提案不丢失）';
  const textarea = doc.createElement('textarea');
  textarea.className = 'review-draft-input';
  textarea.rows = 4;
  textarea.value = getReviewDraft(activeDeps.state, proposalId);
  textarea.oninput = () => setReviewDraft(activeDeps.state, proposalId, textarea.value);
  draftLabel.append(textarea);
  panel.append(draftLabel);

  const actions = doc.createElement('div');
  actions.className = 'proposal-actions governance-actions';
  const applyButton = doc.createElement('button');
  applyButton.type = 'button';
  applyButton.className = 'apply-proposal primary-button';
  applyButton.textContent = '发布提案';
  const applyGate = applyGovernanceGate(applyButton, proposal, currentActor);
  const gateReason = doc.createElement('p');
  gateReason.className = 'gate-reason';
  gateReason.textContent =
    !currentActor && proposal.actor
      ? `${applyGate.reason}；审核身份未确认，请确认当前审核者不是作者（${proposal.actor}），作者与审核者需分离`
      : applyGate.reason;

  applyButton.onclick = async () => {
    if (applyGate.canPublish === false || applyButton.disabled) return;
    setReviewDraft(activeDeps.state, proposalId, textarea.value);
    applyButton.disabled = true;
    try {
      const result = await activeDeps.postJson(
        `/workshop/proposals/${encodeURIComponent(proposalId)}/apply`,
        { confirmed: true },
      );
      const selected = activeDeps.state.selectedId;
      if (selected) {
        if (activeDeps.selectKnowledge) activeDeps.selectKnowledge(selected);
        else emitSelectKnowledge(selected);
      }
      renderChangesetPanel(doc, result, `提案 ${proposalId} 已发布`);
      setReviewDraft(activeDeps.state, proposalId, '');
      await refreshGovernancePanel(activeDeps);
    } catch (error) {
      let banner = panel.querySelector('.apply-error') as HTMLElement | null;
      if (!banner) {
        banner = doc.createElement('p');
        banner.className = 'apply-error proposal-errors';
        banner.setAttribute('role', 'alert');
        panel.append(banner);
      }
      banner.textContent = `发布被质量门/服务端拒绝：${errorText(error)}`;
      applyButton.disabled = !governanceGate(proposal, currentActor).canPublish;
    }
  };

  const rejectButton = doc.createElement('button');
  rejectButton.type = 'button';
  rejectButton.className = 'reject-proposal';
  rejectButton.textContent = '驳回提案';
  rejectButton.onclick = async () => {
    const confirmFn =
      activeDeps.confirm ??
      ((message: string) => typeof window !== 'undefined' && window.confirm(message));
    if (!confirmFn(`确认驳回提案 ${proposalId}？Canonical 不会因驳回而改变。`)) return;
    setReviewDraft(activeDeps.state, proposalId, textarea.value);
    const reason = textarea.value.trim() || '审核未通过';
    rejectButton.disabled = true;
    try {
      const result = await activeDeps.postJson(
        `/workshop/proposals/${encodeURIComponent(proposalId)}/reject`,
        { reason },
      );
      renderChangesetPanel(doc, result, `提案 ${proposalId} 已驳回（reason：${reason}）`);
      await refreshGovernancePanel(activeDeps);
    } catch (error) {
      gateReason.textContent = `驳回失败：${errorText(error)}`;
      gateReason.setAttribute('role', 'alert');
    } finally {
      rejectButton.disabled = false;
    }
  };

  actions.append(applyButton, rejectButton);
  panel.append(gateReason, actions);
}
