//! 检索与场景：查询、结果列表、关系图例、三维场景合并。

import { state, element, setLoading, previewText, plainText, toast, hooks, KIND_NAMES, renderer, showDrawer, emptyScene } from './state';
import { api } from './api';
import type { SceneData, RelationEdge } from './splat-renderer';
import type { KnowledgeItem, SearchOutcome } from './types';

export function searchApi(query: string, cursor?: string): Promise<SearchOutcome> {
  return api<SearchOutcome>('/search', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ query, limit: 24, max_depth: 1, ...(cursor ? { cursor } : {}) }),
  });
}

export function renderResults() {
  const container = element('results');
  container.replaceChildren();
  const items = state.items.filter((item) => state.kind === 'all' || item.kind === state.kind);
  element('result-count').textContent = String(items.length);
  if (items.length === 0) {
    const message = document.createElement('p');
    message.className = 'result-message';
    message.textContent = state.items.length === 0 ? '没有命中知识。可尝试更短的关键词或换一个概念。' : '当前类型下没有结果。';
    container.append(message);
  }
  items.forEach((item) => {
    const button = document.createElement('button');
    button.className = `result-card${item.knowledge_id === state.selectedId ? ' active' : ''}`;
    const meta = document.createElement('div');
    meta.className = 'result-meta';
    const dot = document.createElement('i');
    dot.className = item.kind;
    const kind = document.createElement('span');
    kind.textContent = KIND_NAMES[item.kind] ?? item.kind;
    const rank = document.createElement('b');
    rank.textContent = `#${state.items.indexOf(item) + 1}`;
    meta.append(dot, kind, rank);
    const title = document.createElement('h3');
    title.textContent = plainText(item.title) || KIND_NAMES[item.kind] || '未命名';
    const summary = document.createElement('p');
    // Raw payload text is markdown; showing `**bold**` and ``` fences in a result
    // card makes the list look like a dump rather than a set of titles.
    summary.textContent = previewText(item.summary);
    button.append(meta, title, summary);
    button.addEventListener('click', () => void hooks.selectKnowledge(item.knowledge_id));
    container.append(button);
  });
  element('load-more').classList.toggle('hidden', !state.outcome?.slice.next_cursor);
}

export function filteredScene(): SceneData {
  if (state.kind === 'all') return state.scene;
  const visible = new Set(state.items.filter((item) => item.kind === state.kind).map((item) => item.knowledge_id));
  return {
    ...state.scene,
    splats: state.scene.splats.filter((splat) => visible.has(splat.knowledge_id)),
    edges: state.scene.edges.filter((edge) => visible.has(edge.relation_id)),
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
    // Silence looks like a broken renderer; say why there is nothing to draw.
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

export async function runSearch(cursor?: string) {
  const query = state.query.trim();
  if (!query) {
    toast('先输入一个概念或问题');
    element<HTMLInputElement>('search-input').focus();
    return;
  }
  const sequence = ++state.requestSequence;
  setLoading(true);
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
      state.selectedId = null;
      state.detail = null;
      state.evidence = [];
      element('inspector-drawer').classList.add('hidden');
    }
    state.outcome = outcome;
    state.operations.push(outcome);
    updateScene();
    showDrawer('results');
    element('search-status').textContent = `${outcome.cache} · ${outcome.trace.stages.length} 个审计阶段 · ${outcome.audit_status}`;
  } catch (error) {
    if (sequence !== state.requestSequence) return;
    const message = error instanceof Error ? error.message : String(error);
    element('search-status').textContent = '检索失败';
    const container = element('results');
    container.replaceChildren();
    const node = document.createElement('p');
    node.className = 'result-message error';
    node.textContent = message;
    container.append(node);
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
  state.operations = [];
  state.scene = emptyScene();
  state.selectedId = null;
  element<HTMLInputElement>('search-input').value = '';
  renderer?.loadScene(emptyScene());
  ['scene-heading', 'scene-legend', 'search-summary'].forEach((id) => element(id).classList.add('hidden'));
  element('welcome').classList.remove('hidden');
  element('suggestions').classList.remove('hidden');
  element('results').replaceChildren();
  showDrawer(null);
  hooks.renderAudit();
}


hooks.renderResults = () => renderResults();
