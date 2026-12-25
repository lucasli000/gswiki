//! 共享状态与 DOM/文本工具：所有面板的公共底座。
//! 跨模块调用一律走 hooks 注册表，禁止模块间直接互相 import（防环）。

import { api } from './api';
import { loadRenderer, type RendererHandle } from './lazy-renderer';
import { switchLeftTab, type WorkbenchTab } from './workbench-layout';
import type { SceneData } from './splat-renderer';
import type { DocumentDetail, KnowledgeItem, SearchOutcome, CanonicalDetail, EvidenceChain, WorkshopProposal, OrganizationDiagnostics, PairHint, ModelEvaluation, DocumentSummary } from './types';

export const hooks: {
  loadDocuments: () => void;
  selectKnowledge: (id: string) => void;
  openDocument: (documentId: string) => Promise<void>;
  locateInDocument: (knowledgeId: string) => void;
  renderResults: () => void;
  renderAudit: () => void;
} = {
  loadDocuments: () => {},
  selectKnowledge: () => {},
  openDocument: async () => {},
  locateInDocument: () => {},
  renderResults: () => {},
  renderAudit: () => {},
};

export const KIND_NAMES: Record<string, string> = {
  concept: '概念', topic: '主题', assertion: '断言', relation: '关系',
};
export const emptyScene = (): SceneData => ({
  operation_id: '', snapshot_id: '', splat_count: 0, edge_count: 0,
  projection: 'deterministic_search_slice_v2', splats: [], edges: [],
});

export function element<T extends HTMLElement = HTMLElement>(id: string): T {
  const value = document.getElementById(id);
  if (!value) throw new Error(`missing element #${id}`);
  return value as T;
}

export const state = {
  query: '',
  items: [] as KnowledgeItem[],
  outcome: null as SearchOutcome | null,
  outcomeScope: undefined as { scope_type: string; scope_id: string } | null | undefined,
  operations: [] as SearchOutcome[],
  scene: emptyScene(),
  kind: 'all',
  selectedId: null as string | null,
  detail: null as CanonicalDetail | null,
  evidence: [] as EvidenceChain[],
  requestSequence: 0,
  selectionSequence: 0,
  workshopSequence: 0,
  proposals: [] as WorkshopProposal[],
  diagnostics: null as OrganizationDiagnostics | null,
  pairHints: [] as PairHint[],
  evaluations: [] as ModelEvaluation[],
  documents: [] as DocumentSummary[],
  documentQuery: '',
  activeDocument: null as DocumentDetail | null,
  documentSequence: 0,
  memoryScope: null as { scope_type: string; scope_id: string } | null,
  leftTab: 'search' as 'search' | 'review' | 'governance' | 'jobs' | 'harness',
  reviewDrafts: {} as Record<string, string>,
  listView: false,
};

let toastTimer = 0;
export function toast(message: string) {
  const node = element('toast');
  node.textContent = message;
  node.classList.add('visible');
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => node.classList.remove('visible'), 2400);
}

export let renderer: RendererHandle | null = null;
export function setRenderer(handle: RendererHandle | null): void { renderer = handle; }
/** 兼容旧代码的引用形态。 */
export const rendererRef = { get current() { return renderer; } };

export function setLoading(loading: boolean) {
  element('loading').classList.toggle('hidden', !loading);
  element<HTMLButtonElement>('search-submit').disabled = loading;
  if (loading) element('search-status').textContent = '正在检索当前范围…';
}

// 浮窗工作台：阅读只覆盖中央区域，浮窗抽屉只开关自身，互不清空选中状态。
export function showReader() {
  element('center-document-view').classList.remove('hidden');
  element('reader-stage').classList.remove('hidden');
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.classList.toggle('active', button.dataset.nav === 'reader');
  });
  void hooks.loadDocuments();
}

export function hideReader() {
  element('reader-stage').classList.add('hidden');
  element('center-document-view').classList.add('hidden');
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.classList.toggle('active', button.dataset.nav === 'universe');
  });
}

// 浮窗布局：知识宇宙铺满中央，工作台与详情是可独立开关的浮窗；关闭只隐藏窗口，不清状态。
const OVERLAY_DRAWERS = ['audit', 'help', 'workshop', 'settings'] as const;

function compactScreen(doc: Document): boolean {
  try {
    const view = doc.defaultView ?? (typeof window !== 'undefined' ? window : null);
    return Boolean(view?.matchMedia?.('(max-width: 900px)').matches);
  } catch {
    return false;
  }
}

function markActiveNav(doc: Document, active: string): void {
  doc.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.classList.toggle('active', button.dataset.nav === active);
  });
}

export function showLeftPanel(tab: WorkbenchTab, doc: Document = document): void {
  doc.getElementById('workbench-left')?.classList.remove('hidden');
  doc.body.classList.add('left-drawer-open');
  switchLeftTab(state, tab, doc);
  OVERLAY_DRAWERS.forEach((drawer) => doc.getElementById(`${drawer}-drawer`)?.classList.add('hidden'));
  markActiveNav(doc, tab === 'search' ? 'results' : tab === 'governance' ? 'workshop' : tab);
}

export function showDrawer(
  name: 'results' | 'inspector' | 'audit' | 'help' | 'workshop' | 'settings' | null,
  doc: Document = document,
): void {
  if (name === null) {
    doc.getElementById('workbench-left')?.classList.add('hidden');
    doc.getElementById('inspector-drawer')?.classList.add('hidden');
    doc.body.classList.remove('left-drawer-open', 'right-drawer-open');
    OVERLAY_DRAWERS.forEach((drawer) => doc.getElementById(`${drawer}-drawer`)?.classList.add('hidden'));
    markActiveNav(doc, 'universe');
    return;
  }
  if (name === 'results') {
    showLeftPanel('search', doc);
    return;
  }
  if (name === 'inspector') {
    doc.getElementById('inspector-drawer')?.classList.remove('hidden');
    doc.body.classList.add('right-drawer-open');
    if (compactScreen(doc)) {
      // 小屏同时只展示一个浮窗，避免左右互相覆盖。
      doc.getElementById('workbench-left')?.classList.add('hidden');
      doc.body.classList.remove('left-drawer-open');
    }
    OVERLAY_DRAWERS.forEach((drawer) => doc.getElementById(`${drawer}-drawer`)?.classList.add('hidden'));
    markActiveNav(doc, 'results');
    return;
  }
  OVERLAY_DRAWERS.forEach((drawer) => {
    doc.getElementById(`${drawer}-drawer`)?.classList.toggle('hidden', name !== drawer);
  });
  markActiveNav(doc, name);
}

export function closeDrawer(name: string, doc: Document = document): void {
  const targetId =
    name === 'workbench-left' || name === 'results'
      ? 'workbench-left'
      : name === 'inspector'
        ? 'inspector-drawer'
        : `${name}-drawer`;
  doc.getElementById(targetId)?.classList.add('hidden');
  if (targetId === 'workbench-left') doc.body.classList.remove('left-drawer-open');
  if (targetId === 'inspector-drawer') doc.body.classList.remove('right-drawer-open');
}

/// Strip markdown syntax down to readable text for compact surfaces.
export function plainText(value: string): string {
  return value
    .replace(/```[\s\S]*?```/g, ' [代码] ')
    .replace(/`([^`]*)`/g, '$1')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .replace(/(^|[^*])\*([^*\n]+)\*/g, '$1$2')
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/^#{1,6}\s*/gm, '')
    .replace(/^[>-]\s*/gm, '')
    .replace(/\s+/g, ' ')
    .trim();
}

/// First readable sentence of a summary, with markdown removed.
export function previewText(value: string): string {
  const text = plainText(value || '');
  // A concept is minted from a document heading and often carries no body at all.
  // Saying "this revision has no summary" reads like a defect; naming what the row
  // actually is lets the reader decide instead of assuming the page is broken.
  if (text.length === 0) return '概念索引项，无正文';
  return text.length > 110 ? `${text.slice(0, 110)}…` : text;
}

export function shortId(id: string): string {
  return id.length > 24 ? `${id.slice(0, 13)}…${id.slice(-6)}` : id;
}

export function download(name: string, url: string) {
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = name;
  anchor.click();
}

export function fileName(path: string): string {
  const parts = path.split('/');
  return parts[parts.length - 1] || path;
}

export const QUALITY_NAMES: Record<string, string> = { ok: '结构完整', thin: '缺摘要', weak: '内容偏少' };

export function applyTheme(theme: 'light' | 'dark') {
  document.documentElement.dataset.theme = theme;
  renderer?.setTheme(theme);
  try { localStorage.setItem('gswiki-theme', theme); } catch { /* Storage may be disabled. */ }
}

export function setText(id: string, value: string) {
  const node = document.getElementById(id);
  if (node) node.textContent = value;
}
