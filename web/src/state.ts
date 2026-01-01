//! 共享状态与 DOM/文本工具：所有面板的公共底座。
//! 跨模块调用一律走 hooks 注册表，禁止模块间直接互相 import（防环）。

import { api } from './api';
import { loadRenderer, type RendererHandle } from './lazy-renderer';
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
  element('search-status').textContent = loading ? '正在生成全候选与固定快照…' : '本地 Canonical Graph · 只读检索';
}

export function showReader() {
  ['results', 'inspector', 'audit', 'help', 'workshop'].forEach((drawer) =>
    element(`${drawer}-drawer`).classList.add('hidden'));
  element('reader-stage').classList.remove('hidden');
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.classList.toggle('active', button.dataset.nav === 'reader');
  });
  void hooks.loadDocuments();
}

export function hideReader() {
  element('reader-stage').classList.add('hidden');
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.classList.toggle('active', button.dataset.nav === 'universe');
  });
}

export function showDrawer(name: 'results' | 'inspector' | 'audit' | 'help' | 'workshop' | 'settings' | null) {
  if (!element('reader-stage').classList.contains('hidden')) hideReader();
  const rightDrawer = name === 'inspector' || name === 'audit' || name === 'help' || name === 'workshop' || name === 'settings' ? name : null;
  ['inspector', 'audit', 'help', 'workshop', 'settings'].forEach((drawer) => {
    element(`${drawer}-drawer`).classList.toggle('hidden', drawer !== rightDrawer);
  });
  if (name === 'results') element('results-drawer').classList.remove('hidden');
  if (name === null) {
    ['results', 'inspector', 'audit', 'help', 'workshop', 'settings'].forEach((drawer) => element(`${drawer}-drawer`).classList.add('hidden'));
  }
  document.querySelectorAll<HTMLButtonElement>('[data-nav]').forEach((button) => {
    button.classList.toggle('active', button.dataset.nav === (name ?? 'universe') || (name === 'inspector' && button.dataset.nav === 'results'));
  });
}

export function closeDrawer(name: string) {
  element(`${name}-drawer`).classList.add('hidden');
  const anyVisible = ['results', 'inspector', 'audit', 'help', 'workshop', 'settings'].some((drawer) => !element(`${drawer}-drawer`).classList.contains('hidden'));
  if (!anyVisible) showDrawer(null);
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
