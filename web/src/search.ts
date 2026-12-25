//! 检索与场景：查询、结果列表、关系图例、三维场景合并与无 WebGL 等价列表。

import { state, element, setLoading, previewText, plainText, toast, hooks, KIND_NAMES, renderer, showDrawer, emptyScene } from './state';
import { api } from './api';
import { groundingLabel, recallStatusLabel, validityLabel, rankExplanation, emptySearchAdvice } from './present';
import type { SceneData, RelationEdge } from './splat-renderer';
import type { KnowledgeItem, SearchOutcome } from './types';

// [修改内容→影响范围→验证方式] 检索请求仅显式携带 state.memoryScope；失败保留旧 DOM/items/query，
// 结果卡复用于 #results 与 #universe-list，渲染后派发曝光事件；无新增定时器，按钮监听以 WeakSet 防重复绑定。
// 验证：node --test web/tests/layout-search.test.mjs 与 npx tsc --noEmit。

export function searchApi(query: string, cursor?: string): Promise<SearchOutcome> {
  const body: Record<string, unknown> = { query, limit: 24, max_depth: 1 };
  if (cursor) body.cursor = cursor;
  if (state.memoryScope !== null) body.memory_scope = state.memoryScope;
  return api<SearchOutcome>('/search', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
}

const retryBindings = new WeakSet<HTMLElement>();

function bindRetryOnce(): void {
  const button = element<HTMLButtonElement>('search-retry-button');
  if (retryBindings.has(button)) return;
  retryBindings.add(button);
  button.addEventListener('click', () => {
    void runSearch();
  });
}

function appendRankExplanation(container: HTMLElement, item: KnowledgeItem): void {
  const rows = rankExplanation({
    directRelevance: item.direct_relevance,
    matchRoutes: item.match_routes,
    grounding: item.grounding,
    usability: item.usability === undefined || item.usability === null ? null : String(item.usability),
    memoryKind: KIND_NAMES[item.kind] ?? item.kind,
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

/** 构建带文字 badge、aria-selected 与“为什么出现”的统一卡片，供左栏和中央列表共用。 */
export function createResultCard(item: KnowledgeItem, rank: number): HTMLElement {
  const selected = item.knowledge_id === state.selectedId;
  const card = document.createElement('article');
  card.className = `result-card${selected ? ' active' : ''}`;
  card.setAttribute('data-knowledge-id', item.knowledge_id);
  card.setAttribute('role', 'option');
  card.setAttribute('aria-selected', String(selected));
  card.setAttribute('tabindex', '0');

  const meta = document.createElement('div');
  meta.className = 'result-meta';
  const kind = document.createElement('span');
  kind.className = 'text-badge kind-badge';
  kind.setAttribute('data-badge', 'kind');
  kind.textContent = KIND_NAMES[item.kind] ?? item.kind;
  const rankNode = document.createElement('b');
  rankNode.textContent = `#${rank}`;
  meta.append(kind, rankNode);

  const badges = document.createElement('div');
  badges.className = 'badge-row';
  const grounding = document.createElement('span');
  grounding.className = 'text-badge grounding-badge';
  grounding.setAttribute('data-badge', 'grounding');
  const conflicted = Boolean(item.conflicted || item.conflict_state === 'conflicted');
  grounding.textContent = groundingLabel(item.grounding, { conflicted });

  const validity = document.createElement('span');
  validity.className = 'text-badge validity-badge';
  validity.setAttribute('data-badge', 'validity');
  validity.textContent = validityLabel(item.validity);

  const recall = document.createElement('span');
  recall.className = 'text-badge recall-badge';
  recall.setAttribute('data-badge', 'recall');
  recall.textContent = recallStatusLabel(item.recall_status);
  badges.append(grounding, validity, recall);

  const title = document.createElement('h3');
  title.textContent = plainText(item.title) || KIND_NAMES[item.kind] || '未命名';
  const summary = document.createElement('p');
  summary.textContent = previewText(item.summary);

  const details = document.createElement('details');
  details.className = 'rank-why';
  const summaryToggle = document.createElement('summary');
  summaryToggle.textContent = '为什么出现';
  const rows = document.createElement('div');
  rows.className = 'rank-rows';
  appendRankExplanation(rows, item);
  details.append(summaryToggle, rows);

  card.append(meta, badges, title, summary, details);
  card.addEventListener('click', (event) => {
    const target = event.target as HTMLElement | null;
    if (target?.closest?.('details')) return;
    void hooks.selectKnowledge(item.knowledge_id);
  });
  card.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault();
      void hooks.selectKnowledge(item.knowledge_id);
    }
  });
  return card;
}

function renderEmptyAdvice(container: HTMLElement): void {
  const advice = emptySearchAdvice(state.query, state.memoryScope, state.kind === 'all' ? null : state.kind);
  const box = document.createElement('section');
  box.className = 'result-empty-advice';
  const title = document.createElement('h3');
  title.textContent = advice.title;
  const detail = document.createElement('p');
  detail.className = 'result-message';
  detail.textContent = advice.detail;
  const actions = document.createElement('div');
  actions.className = 'empty-actions';

  const labels: Record<string, string> = {
    clear_filters: '清除筛选',
    shorten_query: '缩短查询',
    import: '导入知识',
  };
  for (const action of advice.actions) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'secondary-button';
    button.setAttribute('data-empty-action', action);
    button.textContent = labels[action] ?? action;
    button.addEventListener('click', () => {
      if (action === 'clear_filters') {
        state.kind = 'all';
        state.memoryScope = null;
        const scopeSelect = document.getElementById('scope-select') as HTMLSelectElement | null;
        if (scopeSelect) scopeSelect.value = 'legacy';
        document.querySelectorAll<HTMLButtonElement>('[data-kind]').forEach((chip) => {
          chip.classList.toggle('active', chip.dataset.kind === 'all');
        });
        void runSearch();
      } else if (action === 'shorten_query') {
        const trimmed = state.query.trim();
        const firstToken = trimmed.split(/\s+/)[0] ?? trimmed;
        const suggestion = firstToken.length > 12 ? firstToken.slice(0, 8) : firstToken;
        const input = element<HTMLInputElement>('search-input');
        if (suggestion && suggestion !== trimmed) {
          input.value = suggestion;
          state.query = suggestion;
        }
        input.focus();
        toast('已给出较短查询示例并聚焦输入框，可调整后重新检索');
      } else if (action === 'import') {
        element<HTMLButtonElement>('import-open-button').click();
      }
    });
    actions.append(button);
  }
  box.append(title, detail, actions);
  container.append(box);
}

function renderCardList(container: HTMLElement, items: KnowledgeItem[]): void {
  container.replaceChildren();
  if (items.length === 0) {
    if (state.items.length === 0) renderEmptyAdvice(container);
    else {
      const message = document.createElement('p');
      message.className = 'result-message';
      message.textContent = '当前类型过滤下没有结果，可清除类型筛选。';
      container.append(message);
    }
    return;
  }
  items.forEach((item, index) => container.append(createResultCard(item, index + 1)));
}

export function renderResults() {
  bindRetryOnce();
  const items = state.items.filter((item) => state.kind === 'all' || item.kind === state.kind);
  element('result-count').textContent = String(items.length);
  renderCardList(element('results'), items);
  renderCardList(element('universe-list'), items);
  element('load-more').classList.toggle('hidden', !state.outcome?.slice.next_cursor);
  window.dispatchEvent(new CustomEvent('gswiki:search-rendered', {
    detail: {
      operationId: state.outcome?.operation_id,
      decisionId: state.outcome?.decision_id ?? null,
      ids: items.map((item) => item.knowledge_id),
      memoryScope: state.outcomeScope !== undefined ? state.outcomeScope : state.memoryScope,
    },
  }));
}

export function filteredScene(): SceneData {
  if (state.kind === 'all') return state.scene;
  const visible = new Set(state.items.filter((item) => item.kind === state.kind).map((item) => item.knowledge_id));
  const endpointsVisible = (edge: SceneData['edges'][number]) => {
    if (edge.from_id && edge.to_id) return visible.has(edge.from_id) && visible.has(edge.to_id);
    const participants = edge.participants ?? [];
    const subject = participants.find((p) => p.role === 'subject')?.knowledge_id;
    const object = participants.find((p) => p.role === 'object')?.knowledge_id;
    const ids = subject && object ? [subject, object] : participants.map((p) => p.knowledge_id);
    return ids.length > 0 && ids.every((id) => visible.has(id));
  };
  return {
    ...state.scene,
    splats: state.scene.splats.filter((splat) => visible.has(splat.knowledge_id)),
    edges: state.kind === 'relation'
      ? state.scene.edges.filter((edge) => visible.has(edge.relation_id) || endpointsVisible(edge))
      : state.scene.edges.filter(endpointsVisible),
  };
}

export const RELATION_FAMILIES: Array<[string, string, string]> = [
  ['dependency', '依赖', '#5b8def'],
  ['causal', '因果', '#d9a04a'],
  ['conflict', '冲突', '#d96c78'],
  ['structural', '结构', '#9b87e0'],
  ['semantic', '语义', '#4fb6a5'],
  ['evidential', '证据', '#9aa4b8'],
  ['temporal', '时序', '#bf96d8'],
  ['support', '支撑', '#6fbf73'],
  ['attribution', '归属', '#8fa4a8'],
  ['layout', '版面', '#b9bcc7'],
];

/** Explain the edge colours and state how much of the graph is not knowledge. */
export function renderRelationLegend(edges: SceneData['edges']) {
  const legend = element('relation-legend');
  legend.replaceChildren();
  legend.classList.remove('hidden');
  if (edges.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'legend-note';
    empty.textContent = '本次结果之间没有关系记录，试试更聚焦的查询';
    legend.append(empty);
    return;
  }
  const counts = new Map<string, number>();
  edges.forEach((edge) => {
    const family = (edge as { family?: string }).family ?? 'semantic';
    counts.set(family, (counts.get(family) ?? 0) + 1);
  });
  RELATION_FAMILIES.filter(([family]) => counts.has(family)).forEach(([family, label, colour]) => {
    const row = document.createElement('div');
    row.className = 'legend-row';
    const dot = document.createElement('span');
    dot.className = 'legend-dot';
    dot.style.background = colour;
    const text = document.createElement('span');
    text.textContent = `${label} ${counts.get(family) ?? 0}`;
    row.append(dot, text);
    legend.append(row);
  });
  const layout = counts.get('layout') ?? 0;
  const note = document.createElement('div');
  note.className = 'legend-note';
  note.textContent =
    layout === edges.length
      ? '全部为文档版面关系：语义关系尚未进入图谱'
      : layout > 0
        ? `其中 ${layout} 条为版面关系，不构成知识`
        : '全部为语义关系';
  legend.append(note);
}

export function updateScene() {
  const scene = filteredScene();
  renderer?.loadScene(scene);
  element('scene-heading').classList.remove('hidden');
  element('scene-legend').classList.remove('hidden');
  element('scene-query').textContent = state.query;
  element('scene-subtitle').textContent = `${scene.splat_count} 个知识节点 · ${scene.edge_count} 条快照内关系 · ${state.outcome?.audit_status ?? ''}`;
  element('welcome').classList.add('hidden');
  element('suggestions').classList.add('hidden');
  element('search-summary').classList.remove('hidden');
  element('summary-nodes').textContent = String(scene.splat_count);
  element('summary-edges').textContent = String(scene.edge_count);
  renderRelationLegend(scene.edges);
  element('summary-snapshot').textContent = state.outcome?.snapshot_id ?? '';
  renderResults();
  hooks.renderAudit();
}

export function mergeScene(previous: SceneData, next: SceneData): SceneData {
  const splats = new Map(previous.splats.map((splat) => [splat.knowledge_id, splat]));
  next.splats.forEach((splat) => splats.set(splat.knowledge_id, splat));
  const edges = new Map<string, RelationEdge>();
  [...previous.edges, ...next.edges].forEach((edge) => {
    const existing = edges.get(edge.relation_id);
    if (!existing) edges.set(edge.relation_id, edge);
    else {
      const participants = new Map(existing.participants.map((participant) => [participant.knowledge_id, participant]));
      edge.participants.forEach((participant) => participants.set(participant.knowledge_id, participant));
      existing.participants = [...participants.values()];
    }
  });
  return {
    ...next,
    splats: [...splats.values()],
    edges: [...edges.values()],
    splat_count: splats.size,
    edge_count: edges.size,
  };
}

export async function runSearch(cursor?: string, options?: { reveal?: boolean }) {
  const reveal = options?.reveal ?? true;
  bindRetryOnce();
  const query = state.query.trim();
  if (!query) {
    toast('先输入一个概念或问题');
    element<HTMLInputElement>('search-input').focus();
    return;
  }
  const sequence = ++state.requestSequence;
  const requestedScope = state.memoryScope;
  setLoading(true);
  element('search-retry-button').classList.add('hidden');
  element('search-error-note').classList.add('hidden');
  try {
    const outcome = await searchApi(query, cursor);
    const scene = await api<SceneData>(`/scene/${encodeURIComponent(outcome.operation_id)}`);
    if (sequence !== state.requestSequence) return;
    if (cursor) {
      const known = new Set(state.items.map((item) => item.knowledge_id));
      state.items.push(...outcome.slice.items.filter((item) => !known.has(item.knowledge_id)));
      state.scene = mergeScene(state.scene, scene);
    } else {
      state.items = outcome.slice.items;
      state.scene = scene;
      state.operations = [];
      // 不清 selectedId/detail/evidence，也不隐藏常驻右栏。
    }
    state.outcome = outcome;
    state.outcomeScope = requestedScope;
    state.operations.push(outcome);
    updateScene();
    if (reveal) showDrawer('results');
    if (state.selectedId && state.items.some((item) => item.knowledge_id === state.selectedId)) {
      hooks.selectKnowledge(state.selectedId);
    }
    element('search-status').textContent = `${outcome.cache} · ${outcome.trace.stages.length} 个审计阶段 · ${outcome.audit_status}`;
  } catch (error) {
    if (sequence !== state.requestSequence) return;
    const message = error instanceof Error ? error.message : String(error);
    // 失败只提示，保留 #results 旧 DOM、state.items、query 与右侧选中详情。
    element('search-status').textContent = `检索失败（已保留现有结果）：${message}`;
    const note = element('search-error-note');
    note.textContent = `检索失败：${message}。查询与现有结果已保留，可点击“重试检索”。`;
    note.classList.remove('hidden');
    element('search-retry-button').classList.remove('hidden');
    showDrawer('results');
    toast(message);
  } finally {
    if (sequence === state.requestSequence) setLoading(false);
  }
}

export function clearScene() {
  state.requestSequence += 1;
  state.query = '';
  state.items = [];
  state.outcome = null;
  state.outcomeScope = undefined;
  state.operations = [];
  state.scene = emptyScene();
  state.selectedId = null;
  state.detail = null;
  state.evidence = [];
  element<HTMLInputElement>('search-input').value = '';
  renderer?.loadScene(emptyScene());
  ['scene-heading', 'scene-legend', 'search-summary'].forEach((id) => element(id).classList.add('hidden'));
  element('welcome').classList.remove('hidden');
  element('suggestions').classList.remove('hidden');
  element('search-retry-button').classList.add('hidden');
  element('search-error-note').classList.add('hidden');
  renderResults();
  hooks.renderAudit();
}

hooks.renderResults = () => renderResults();
