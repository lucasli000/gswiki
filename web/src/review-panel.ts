/**
 * [修改内容→影响范围→验证方式] 到期复习（先展开后评分、幂等 event_id）、详情反馈与召回状态面板；
 * 仅操作复习/详情状态容器与 /memory、/msp 端点；验证：workbench-features.test.mjs + tsc --noEmit。
 * 副作用说明：模块内缓存仅保存待重试 event_id/occurredAt 与展开摘要；按钮 onclick 覆写幂等，无定时器；
 * scope-changed 监听在重复 mount 时先解绑旧回调再绑定新回调，保持单实例。
 */
import { reviewStatusLabel, searchScopeSummary, recallStatusLabel, formatLocalDateTime } from './present';
import { payloadBody } from './payload';

export interface ReviewMemoryScope {
  scope_type: string;
  scope_id: string;
}

export type ApiCall = (
  path: string,
  init?: RequestInit,
  options?: { timeoutMs?: number },
) => Promise<any>;
export type PostJsonCall = (
  path: string,
  body: unknown,
  options?: { timeoutMs?: number },
) => Promise<any>;

export interface ReviewStateLike {
  memoryScope?: ReviewMemoryScope | null;
}

export interface ReviewDeps {
  api: ApiCall;
  postJson: PostJsonCall;
  state: ReviewStateLike;
  document?: Document;
  selectKnowledge?: (id: string) => void;
}

export interface DetailActionDeps {
  api: ApiCall;
  postJson: PostJsonCall;
  state: ReviewStateLike & {
    selectedId?: string | null;
    detail?: any;
    outcome?: any;
    query?: string;
    items?: Array<{ knowledge_id?: string; recall_status?: string | null }>;
  };
  document?: Document;
  confirm?: (message: string) => boolean;
  prompt?: (message: string, initial?: string) => string | null;
  selectKnowledge?: (id: string) => void;
}

export const QUALITY_LABELS = [
  '0 完全没记住',
  '1 很吃力',
  '2 有点模糊',
  '3 一般',
  '4 较轻松',
  '5 立刻想起',
];

export function createEventId(): string {
  const cryptoObj = (globalThis as { crypto?: Crypto }).crypto;
  if (cryptoObj && typeof cryptoObj.randomUUID === 'function') return cryptoObj.randomUUID();
  return `evt-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

/** 按键保存待重试事件 ID：创建一次、成功后 clear、失败保留供下次重试。 */
export class EventIdRegistry {
  private readonly ids = new Map<string, string>();
  private readonly makeId: () => string;

  constructor(makeId: () => string = createEventId) {
    this.makeId = makeId;
  }

  get(key: string): string {
    const existing = this.ids.get(key);
    if (existing) return existing;
    const created = this.makeId();
    this.ids.set(key, created);
    return created;
  }

  peek(key: string): string | undefined {
    return this.ids.get(key);
  }

  clear(key: string): void {
    this.ids.delete(key);
  }
}

export function knowledgeIdString(value: unknown): string {
  if (typeof value === 'string') return value;
  if (value && typeof value === 'object' && 'value' in value) {
    const inner = (value as { value?: unknown }).value;
    if (typeof inner === 'string') return inner;
  }
  return '';
}

export function normalizeDueItems(raw: any): any[] {
  if (Array.isArray(raw)) return raw;
  if (raw && Array.isArray(raw.items)) return raw.items;
  if (raw && Array.isArray(raw.due)) return raw.due;
  return [];
}

export function dueRequestPath(scope?: ReviewMemoryScope | null): string {
  if (!scope) return '/memory/due';
  const params = new URLSearchParams();
  params.set('scope_type', scope.scope_type);
  params.set('scope_id', scope.scope_type === 'global' ? '' : (scope.scope_id ?? ''));
  return `/memory/due?${params.toString()}`;
}

export function reviewDueAt(response: any): string | null {
  const candidate =
    response?.due_at ??
    response?.state?.due_at ??
    response?.legacy?.due_at ??
    response?.scoped?.state?.due_at;
  return typeof candidate === 'string' && candidate.trim() ? candidate : null;
}

export function canonicalSummaryText(detail: any): string {
  const payload = payloadBody(detail);
  for (const candidate of [payload.summary, payload.description, payload.claim_text, detail?.summary]) {
    if (typeof candidate === 'string' && candidate.trim()) return candidate;
  }
  return '（该对象暂无正文摘要）';
}

export function buildReviewBody(options: {
  quality: number;
  eventId: string;
  occurredAt: string;
  memoryScope?: ReviewMemoryScope | null;
}): Record<string, unknown> {
  const scope = options.memoryScope ?? null;
  const harnessId =
    scope?.scope_type === 'harness' && scope.scope_id ? scope.scope_id : 'workbench';
  return {
    quality: options.quality,
    harness_id: harnessId,
    event_id: options.eventId,
    occurred_at: options.occurredAt,
    memory_scope: scope,
  };
}

export function reviewCardViewModel(item: any, session: ReviewSession) {
  const id = knowledgeIdString(item?.knowledge_id ?? item?.id);
  const expanded = session.isExpanded(id);
  const status = item?.review_status ?? item?.state?.review_status ?? 'due';
  return {
    id,
    title: item?.title || '未命名知识',
    badge: `复习状态：${reviewStatusLabel(status === 'scheduled' ? 'due' : status)}`,
    summary: expanded ? session.summaryFor(id) : null,
    ratingEnabled: expanded,
    submitting: session.isSubmitting(id),
  };
}

export class ReviewSession {
  items: any[];
  readonly attempts = new EventIdRegistry();
  private readonly attemptTimes = new Map<string, string>();
  private readonly expandedSummaries = new Map<string, string>();
  private readonly inFlight = new Set<string>();

  constructor(items: any[] = []) {
    this.items = [...items];
  }

  replaceItems(items: any[]): void {
    this.items = [...items];
    const keep = new Set(items.map((item) => knowledgeIdString(item?.knowledge_id ?? item?.id)));
    for (const id of Array.from(this.expandedSummaries.keys())) {
      if (!keep.has(id)) this.expandedSummaries.delete(id);
    }
  }

  isExpanded(itemId: string): boolean {
    return this.expandedSummaries.has(itemId);
  }

  summaryFor(itemId: string): string | null {
    return this.expandedSummaries.get(itemId) ?? null;
  }

  isSubmitting(itemId: string): boolean {
    return this.inFlight.has(itemId);
  }

  private attemptKey(itemId: string, quality: number, scope?: ReviewMemoryScope | null): string {
    return `${scope?.scope_type || 'none'}:${scope?.scope_id || ''}:${itemId}:${quality}`;
  }

  attemptEventId(itemId: string, quality?: number, memoryScope?: ReviewMemoryScope | null): string | undefined {
    if (quality !== undefined) return this.attempts.peek(this.attemptKey(itemId, quality, memoryScope));
    for (const key of this.attemptTimes.keys()) {
      if (key.includes(`:${itemId}:`)) return this.attempts.peek(key);
    }
    return undefined;
  }

  async expand(itemId: string, loadCanonical: (id: string) => Promise<any>): Promise<string> {
    const detail = await loadCanonical(itemId);
    const summary = canonicalSummaryText(detail);
    this.expandedSummaries.set(itemId, summary);
    return summary;
  }

  async submitReview(
    itemId: string,
    quality: number,
    sendReview: (body: Record<string, unknown>) => Promise<any>,
    options: { memoryScope?: ReviewMemoryScope | null; occurredAt?: string } = {},
  ): Promise<string> {
    if (this.inFlight.has(itemId)) {
      throw new Error('该条目正在提交复习评分，请勿重复点击');
    }
    this.inFlight.add(itemId);
    const scope = options.memoryScope ?? null;
    const key = this.attemptKey(itemId, quality, scope);
    const eventId = this.attempts.get(key);
    const occurredAt = this.attemptTimes.get(key) ?? options.occurredAt ?? new Date().toISOString();
    this.attemptTimes.set(key, occurredAt);
    const body = buildReviewBody({
      quality,
      eventId,
      occurredAt,
      memoryScope: scope,
    });
    try {
      const response = await sendReview(body);
      const dueAt = reviewDueAt(response) ?? '已重新排程';
      this.attempts.clear(key);
      this.attemptTimes.delete(key);
      this.expandedSummaries.delete(itemId);
      this.items = this.items.filter(
        (item) => knowledgeIdString(item?.knowledge_id ?? item?.id) !== itemId,
      );
      return dueAt;
    } finally {
      this.inFlight.delete(itemId);
    }
  }
}

function docOf(deps: { document?: Document }): Document {
  return deps.document ?? document;
}

function setNodeHidden(node: HTMLElement | null, hidden: boolean): void {
  if (!node) return;
  node.classList.toggle('hidden', hidden);
  (node as HTMLElement & { hidden?: boolean }).hidden = hidden;
}

function setElementText(doc: Document, id: string, text: string): void {
  const node = doc.getElementById(id);
  if (node) node.textContent = text;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function emitSelectKnowledge(id: string): void {
  if (!id) return;
  const win = (globalThis as { window?: Window }).window;
  if (win?.dispatchEvent && typeof CustomEvent === 'function') {
    win.dispatchEvent(new CustomEvent('gswiki:select-knowledge', { detail: { id } }));
  }
}

let reviewSession: ReviewSession | null = null;
const reviewCardErrors = new Map<string, string>();
let reviewFeedbackNote = '';
let reviewDeps: ReviewDeps | null = null;
let reviewLoading = false;
let dueRefreshSequence = 0;
let cleanupScopeListener: (() => void) | null = null;

function renderDueReviews(feedbackNote?: string): void {
  if (!reviewDeps || !reviewSession) return;
  if (feedbackNote !== undefined) reviewFeedbackNote = feedbackNote;
  const doc = docOf(reviewDeps);
  const scopeNote = doc.getElementById('review-scope-note');
  if (scopeNote) {
    const scope = reviewDeps.state.memoryScope ?? null;
    scopeNote.textContent = scope
      ? `当前复习范围：${searchScopeSummary(scope)}（仅显示到期标题，展开后再评分）`
      : '当前复习范围：未指定范围（兼容列表；展开标题后才评分）';
  }
  const list = doc.getElementById('review-list');
  if (!list) return;
  list.replaceChildren();
  setNodeHidden(doc.getElementById('review-empty'), reviewSession.items.length > 0);

  if (reviewFeedbackNote) {
    const note = doc.createElement('p');
    note.className = 'review-feedback-note';
    note.setAttribute('role', 'status');
    note.textContent = reviewFeedbackNote;
    list.append(note);
  }

  for (const item of reviewSession.items) {
    const id = knowledgeIdString(item?.knowledge_id ?? item?.id);
    const vm = reviewCardViewModel(item, reviewSession);
    const card = doc.createElement('article');
    card.className = 'review-card';
    card.dataset.knowledgeId = id;

    const top = doc.createElement('div');
    top.className = 'review-card-top';
    const title = doc.createElement('strong');
    title.textContent = vm.title;
    const badge = doc.createElement('span');
    badge.className = 'review-status proposal-badge';
    badge.textContent = vm.badge;
    top.append(title, badge);
    card.append(top);

    if (!vm.ratingEnabled) {
      const expand = doc.createElement('button');
      expand.type = 'button';
      expand.className = 'review-expand-button';
      expand.textContent = '展开内容';
      expand.disabled = reviewSession.isExpanded(id);
      expand.onclick = () => void handleExpandReview(id, expand);
      card.append(expand);
    } else {
      const body = doc.createElement('p');
      body.className = 'review-summary';
      body.textContent = vm.summary;
      card.append(body);

      const ratings = doc.createElement('div');
      ratings.className = 'review-quality-buttons';
      QUALITY_LABELS.forEach((label, quality) => {
        const button = doc.createElement('button');
        button.type = 'button';
        button.className = quality === 0 ? 'review-quality quality-zero' : 'review-quality';
        button.textContent = label;
        button.disabled = vm.submitting || reviewLoading;
        button.onclick = () => void handleSubmitReview(id, quality);
        ratings.append(button);
      });
      card.append(ratings);
    }

    const err = reviewCardErrors.get(id);
    if (err) {
      const errorNode = doc.createElement('p');
      errorNode.className = 'review-error';
      errorNode.textContent = err;
      card.append(errorNode);
    }
    list.append(card);
  }
}

async function handleExpandReview(id: string, button: HTMLElement): Promise<void> {
  if (!reviewDeps || !reviewSession) return;
  button.textContent = '正在读取内容…';
  (button as HTMLButtonElement).disabled = true;
  try {
    await reviewSession.expand(id, (knowledgeId) =>
      reviewDeps!.api(`/canonical/${encodeURIComponent(knowledgeId)}`),
    );
    reviewCardErrors.delete(id);
    renderDueReviews();
  } catch (error) {
    reviewCardErrors.set(id, `展开内容失败：${errorText(error)}（可再次点击展开）`);
    renderDueReviews();
  }
}

export async function handleSubmitReview(
  id: string,
  quality: number,
  memoryScope?: ReviewMemoryScope | null,
): Promise<void> {
  if (!reviewDeps || !reviewSession) return;
  const scope = memoryScope !== undefined ? memoryScope : (reviewDeps.state.memoryScope ?? null);
  const pending = reviewSession.submitReview(
    id,
    quality,
    (body) =>
      reviewDeps!.postJson(
        `/memory/${encodeURIComponent(id)}/review`,
        body,
      ),
    { memoryScope: scope },
  );
  // submitReview 同步登记 inFlight 后立即重绘，让评分按钮在请求期间处于 disabled。
  renderDueReviews();
  try {
    const dueAt = await pending;
    reviewCardErrors.delete(id);
    renderDueReviews(`下次复习：${formatLocalDateTime(String(dueAt ?? ''))}`);
  } catch (error) {
    reviewCardErrors.set(id, `评分未保存：${errorText(error)}（点击原按钮重试，沿用同一事件 ID）`);
    renderDueReviews();
  }
}

export async function refreshDuePanel(deps?: ReviewDeps): Promise<void> {
  const activeDeps = deps ?? reviewDeps;
  if (!activeDeps) return;
  reviewDeps = activeDeps;
  const seq = ++dueRefreshSequence;
  const requestedScopePath = dueRequestPath(activeDeps.state.memoryScope ?? null);
  const note = docOf(activeDeps).getElementById('review-scope-note');
  reviewLoading = true;
  renderDueReviews();
  const existingRatings = docOf(activeDeps).getElementById('review-list')?.querySelectorAll('.review-quality') ?? [];
  existingRatings.forEach((button) => { (button as HTMLButtonElement).disabled = true; });
  try {
    const raw = await activeDeps.api(requestedScopePath);
    if (
      seq !== dueRefreshSequence ||
      dueRequestPath(activeDeps.state.memoryScope ?? null) !== requestedScopePath
    ) return;
    const items = normalizeDueItems(raw);
    if (!reviewSession) reviewSession = new ReviewSession(items);
    else reviewSession.replaceItems(items);
    reviewFeedbackNote = '';
    reviewLoading = false;
    renderDueReviews();
  } catch (error) {
    if (
      seq !== dueRefreshSequence ||
      dueRequestPath(activeDeps.state.memoryScope ?? null) !== requestedScopePath
    ) return;
    reviewLoading = false;
    renderDueReviews();
    if (note) note.textContent = `到期复习加载失败：${errorText(error)}`;
  }
}

export function mountReviewPanel(deps: ReviewDeps): void {
  reviewDeps = deps;
  const doc = docOf(deps);
  const refreshButton = doc.getElementById('refresh-due-button') as HTMLButtonElement | null;
  if (refreshButton) refreshButton.onclick = () => void refreshDuePanel(deps);
  cleanupScopeListener?.();
  cleanupScopeListener = null;
  const win = (globalThis as { window?: Window }).window;
  if (win?.addEventListener && win?.removeEventListener) {
    const onScopeChanged = () => {
      void refreshDuePanel(deps);
    };
    win.addEventListener('gswiki:scope-changed', onScopeChanged);
    cleanupScopeListener = () => win.removeEventListener('gswiki:scope-changed', onScopeChanged);
  }
}

/* ------------------------- 详情反馈与召回状态 ------------------------- */

const detailEventIds = new EventIdRegistry();
const detailOccurredAt = new Map<string, string>();

function detailAttemptTime(key: string): string {
  const existing = detailOccurredAt.get(key);
  if (existing) return existing;
  const created = new Date().toISOString();
  detailOccurredAt.set(key, created);
  return created;
}
const detailInFlight = new Set<string>();

export function mspEnvelope(event: string, payload: Record<string, unknown>) {
  return { protocol: 'msp/1', harness: 'workbench', event, payload };
}

function setActionStatus(deps: DetailActionDeps, text: string): void {
  setElementText(docOf(deps), 'memory-action-status', text);
}

function selectedKnowledgeId(deps: DetailActionDeps): string {
  return (
    deps.state.selectedId ||
    knowledgeIdString(deps.state.detail?.knowledge_id) ||
    ''
  );
}

function selectedTitle(deps: DetailActionDeps, id: string): string {
  const payload = payloadBody(deps.state.detail);
  const direct =
    payload.name ||
    (typeof payload.claim_text === 'string' ? payload.claim_text.split('\n')[0] : '');
  if (direct) return String(direct);
  const items = deps.state.outcome?.slice?.items;
  if (Array.isArray(items)) {
    const found = items.find(
      (item: any) => knowledgeIdString(item?.knowledge_id ?? item?.id) === id,
    );
    if (found?.title) return String(found.title);
  }
  return id;
}

function outcomeContainsItem(outcome: any, id: string): boolean {
  const items = outcome?.slice?.items;
  if (!Array.isArray(items)) return false;
  return items.some((item: any) => knowledgeIdString(item?.knowledge_id ?? item?.id) === id);
}

async function sendHelpfulFeedback(deps: DetailActionDeps, rating: 1 | -1): Promise<void> {
  const id = selectedKnowledgeId(deps);
  if (!id) {
    setActionStatus(deps, '请先选择一条知识再记录意见');
    return;
  }
  const title = selectedTitle(deps, id);
  const polarity = rating === 1 ? '正面反馈：有帮助' : '负面反馈：无帮助';
  const payload: Record<string, unknown> = {
    content: `${polarity} — ${title}`,
    rating,
  };
  if (deps.state.memoryScope) payload.memory_scope = deps.state.memoryScope;
  try {
    await deps.postJson('/msp', mspEnvelope('signal.feedback', payload));
    setActionStatus(deps, '已记录到意见信箱（不改变排序）；如需影响排序请使用已采用或需要纠正');
  } catch (error) {
    setActionStatus(deps, `意见记录失败：${errorText(error)}`);
  }
}

async function sendAppliedFeedback(deps: DetailActionDeps): Promise<void> {
  const id = selectedKnowledgeId(deps);
  const outcome = deps.state.outcome;
  const decisionId = outcome?.decision_id;
  if (!id || !outcome?.operation_id || !decisionId || !outcomeContainsItem(outcome, id)) {
    setActionStatus(
      deps,
      '无法记录采用归因：需要当前详情来自本轮检索结果（含 decision_id）且条目仍在当前快照中',
    );
    return;
  }
  const operationId = String(outcome.operation_id);
  const key = `applied:${operationId}:${id}`;
  if (detailInFlight.has(key)) return;
  detailInFlight.add(key);
  const eventId = detailEventIds.get(key);
  const memoryScope = deps.state.memoryScope ?? null;
  try {
    await deps.postJson(
      `/search/${encodeURIComponent(operationId)}/exposed`,
      { knowledge_ids: [id], memory_scope: memoryScope },
    );
    await deps.postJson(
      '/msp',
      mspEnvelope('memory.access', {
        action: 'applied',
        operation_id: operationId,
        decision_id: decisionId,
        rank_state_epoch: outcome.rank_state_epoch ?? null,
        memory_scope: memoryScope,
        knowledge_ids: [id],
        event_id: eventId,
        occurred_at: detailAttemptTime(key),
      }),
    );
    detailEventIds.clear(key);
    detailOccurredAt.delete(key);
    setActionStatus(deps, '已记录采用归因；新查询使用新排序，当前快照顺序不变');
  } catch (error) {
    setActionStatus(deps, `采用归因失败：${errorText(error)}（重试会复用同一事件 ID）`);
  } finally {
    detailInFlight.delete(key);
  }
}

async function sendCorrectionFeedback(deps: DetailActionDeps): Promise<void> {
  const id = selectedKnowledgeId(deps);
  if (!id) {
    setActionStatus(deps, '请先选择一条知识再提交纠正');
    return;
  }
  const promptFn =
    deps.prompt ??
    ((message: string, initial?: string) =>
      typeof window !== 'undefined' ? window.prompt(message, initial) : null);
  const input = promptFn('请填写需要纠正的内容说明（留空取消）', '');
  const correction = (input ?? '').trim();
  if (!correction) return;
  const title = selectedTitle(deps, id);
  try {
    await deps.postJson(
      '/msp',
      mspEnvelope('signal.corrected', {
        task: deps.state.query?.trim() || title,
        action: '知识纠正',
        result: title,
        correction,
      }),
    );
    setActionStatus(deps, '已提交纠正学习信号');
  } catch (error) {
    setActionStatus(deps, `纠正信号提交失败：${errorText(error)}`);
  }
}

export function recallScopeForState(memoryScope?: ReviewMemoryScope | null): ReviewMemoryScope {
  return memoryScope ?? { scope_type: 'global', scope_id: '' };
}

async function sendRecallAction(
  deps: DetailActionDeps,
  action: 'retire' | 'dormant' | 'resume' | 'restore',
): Promise<void> {
  const id = selectedKnowledgeId(deps);
  if (!id) {
    setActionStatus(deps, '请先选择一条知识再调整召回状态');
    return;
  }
  const scope = recallScopeForState(deps.state.memoryScope ?? null);
  const scopeSummary = searchScopeSummary(scope);
  const scopeNotice = deps.state.memoryScope
    ? `当前选择范围：${scopeSummary}（显式 scope）`
    : '未指定当前 scope：将在全局范围执行（显式 global scope）';
  const actionLabel =
    action === 'retire'
      ? '退休'
      : action === 'dormant'
        ? '休眠'
        : action === 'resume'
          ? '唤醒休眠'
          : '恢复退休召回';
  const confirmFn =
    deps.confirm ?? ((message: string) => typeof window !== 'undefined' && window.confirm(message));
  if (!confirmFn(`${actionLabel}「${selectedTitle(deps, id)}」？\n\n${scopeNotice}。\n此操作只调整召回状态，不会物理删除知识或审计记录。`)) {
    return;
  }

  const key = `${action}:${id}`;
  if (detailInFlight.has(key)) return;
  detailInFlight.add(key);
  const eventId = detailEventIds.get(key);
  try {
    const response = await deps.postJson(`/memory/${encodeURIComponent(id)}/recall`, {
      action,
      scope,
      event_id: eventId,
      occurred_at: detailAttemptTime(key),
    });
    detailEventIds.clear(key);
    detailOccurredAt.delete(key);
    const recallValue = response?.recall_status !== undefined
      ? response.recall_status
      : response?.result?.recall_status !== undefined
        ? response.result.recall_status
        : response?.state?.recall_status;
    if (recallValue !== undefined) {
      setElementText(docOf(deps), 'detail-recall-status', `召回：${recallStatusLabel(recallValue)}`);
      if (Array.isArray(deps.state.items)) {
        for (const item of deps.state.items) {
          if (item?.knowledge_id === id) item.recall_status = recallValue;
        }
      }
    }
    setActionStatus(deps, `已${actionLabel}（scope：${scopeSummary}）；不会物理删除，已刷新当前详情`);
    if (deps.selectKnowledge) deps.selectKnowledge(id);
    else emitSelectKnowledge(id);
  } catch (error) {
    setActionStatus(deps, `${actionLabel}失败：${errorText(error)}（可重试，沿用同一事件 ID）`);
  } finally {
    detailInFlight.delete(key);
  }
}

export function bindDetailMemoryActions(deps: DetailActionDeps): void {
  const doc = docOf(deps);
  const bind = (id: string, handler: () => Promise<void>) => {
    const button = doc.getElementById(id) as HTMLButtonElement | null;
    if (button) {
      button.onclick = async () => {
        if (button.disabled) return;
        button.disabled = true;
        try {
          await handler();
        } finally {
          button.disabled = false;
        }
      };
    }
  };
  bind('feedback-helpful', () => sendHelpfulFeedback(deps, 1));
  bind('feedback-unhelpful', () => sendHelpfulFeedback(deps, -1));
  bind('feedback-applied', () => sendAppliedFeedback(deps));
  bind('feedback-correct', () => sendCorrectionFeedback(deps));
  bind('recall-retire', () => sendRecallAction(deps, 'retire'));
  bind('recall-dormant', () => sendRecallAction(deps, 'dormant'));
  bind('recall-resume', () => sendRecallAction(deps, 'resume'));
  bind('recall-restore', () => sendRecallAction(deps, 'restore'));
}
