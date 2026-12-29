/**
 * [修改内容→影响范围→验证方式] 第三大脑四大子工作台（书架与盲区 / 免疫账本 / 技能锻造与回放 / 时间线与影响面）：
 * 导出纯状态映射、子 tab 切换与可注入 doc 的 DOM 渲染函数，并提供 mountBrainWorkbench 事件绑定与按需加载。
 * 安全契约：所有来自 DB/API 的字符串一律通过 createElement + textContent 写入 DOM，绝不使用 innerHTML；
 * 子 tab 切换只改 4 个子面板的 hidden/aria-selected/class，不读写 query/selectedId/reviewDrafts。
 * 副作用状态声明：本模块不使用 setInterval；仅绑定按钮 click/change 事件与 beforeunload 清理，由 stopBrainWorkbench 对称解绑。
 */
import { api, postJson } from './api';

export const BRAIN_SUBTABS = ['shelves', 'immune', 'skills', 'timeline'] as const;
export type BrainSubtab = (typeof BRAIN_SUBTABS)[number];

export type BrainBadgeTone = 'ok' | 'warn' | 'danger' | 'muted';
export interface BrainBadge {
  label: string;
  tone: BrainBadgeTone;
}

/** 状态/动作 → 徽标文案与色调：映射不随展示环境改变。 */
export function formatStateBadge(value: string): BrainBadge {
  const label = String(value ?? '').trim() || 'unknown';
  const key = label.toLowerCase();
  switch (key) {
    case 'compiled':
    case 'sandbox_passed':
    case 'resolved':
    case 'allow':
      return { label, tone: 'ok' };
    case 'shadow':
    case 'ask':
    case 'warn':
    case 'researching':
      return { label, tone: 'warn' };
    case 'draft':
      return { label, tone: 'muted' };
    case 'degraded':
    case 'unresolved_no_source':
    case 'deny':
      return { label, tone: 'danger' };
    default:
      return { label, tone: 'muted' };
  }
}

/** 调用结果摘要：fallback_to_slow_path 为 true 时给出醒目的降级文案。 */
export function summarizeInvokeResult(result: unknown): string {
  const r = asRecord(result);
  const errorText = typeof r.error === 'string' && r.error.trim() ? r.error.trim() : '';
  if (r.fallback_to_slow_path === true) {
    const base = '已降级到慢路径处理：编译技能未产出可用结果，请改用常规检索与推理。';
    return errorText ? `${base}原因：${errorText}` : base;
  }
  if (r.ok === true) {
    const state = str(r.state, 'compiled');
    const duration = num(r.duration_ms);
    return `调用成功（状态 ${state}，耗时 ${duration}ms）。`;
  }
  return `调用未成功：${errorText || '返回 ok=false'}`;
}

/** 只切 4 个子面板的 hidden / aria-selected / active class，绝不触碰 query/selectedId/reviewDrafts。 */
export function switchBrainSubtab(root: ParentNode, subtab: BrainSubtab): void {
  const target: BrainSubtab = BRAIN_SUBTABS.includes(subtab) ? subtab : 'shelves';
  Array.from(root.querySelectorAll<HTMLElement>('[data-brain-subtab]')).forEach((button) => {
    const selected = button.getAttribute('data-brain-subtab') === target;
    button.setAttribute('aria-selected', String(selected));
    button.classList.toggle('active', selected);
  });

  const pool: HTMLElement[] = [];
  const pushUnique = (node: HTMLElement | null | undefined) => {
    if (node && !pool.includes(node)) pool.push(node);
  };
  Array.from(root.querySelectorAll<HTMLElement>('[data-brain-panel]')).forEach(pushUnique);
  Array.from(root.querySelectorAll<HTMLElement>('.brain-sub-panel')).forEach(pushUnique);

  for (const name of BRAIN_SUBTABS) {
    const id = `brain-sub-${name}`;
    let panel = pool.find((el) => el.id === id || el.getAttribute('id') === id) ?? null;
    const docLike = root as Document;
    if (!panel && typeof docLike.getElementById === 'function') {
      panel = docLike.getElementById(id);
    }
    if (!panel) continue;
    const active = name === target;
    panel.classList.toggle('hidden', !active);
    panel.hidden = !active;
  }
}

// ── DOM 构造工具（零 innerHTML） ───────────────────────────────────────────

function asRecord(v: unknown): Record<string, unknown> {
  return v !== null && typeof v === 'object' && !Array.isArray(v)
    ? (v as Record<string, unknown>)
    : {};
}

function asArray(v: unknown): unknown[] {
  return Array.isArray(v) ? v : [];
}

function str(v: unknown, fallback = ''): string {
  if (typeof v === 'string') return v;
  if (v === null || v === undefined) return fallback;
  return String(v);
}

function num(v: unknown): number {
  const n = typeof v === 'number' ? v : Number(v);
  return Number.isFinite(n) ? n : 0;
}

function prettyJson(v: unknown): string {
  const text = JSON.stringify(v === undefined ? null : v, null, 2);
  return text ?? 'null';
}

function makeEl<K extends keyof HTMLElementTagNameMap>(
  doc: Document,
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = doc.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function resetNode(node: HTMLElement): void {
  node.textContent = '';
}

function appendBadge(doc: Document, parent: HTMLElement, value: string): void {
  const badge = formatStateBadge(value);
  parent.appendChild(makeEl(doc, 'span', `brain-badge ${badge.tone}`, badge.label));
}

function appendJsonPre(doc: Document, parent: HTMLElement, value: unknown): void {
  parent.appendChild(makeEl(doc, 'pre', 'brain-json-pre', prettyJson(value)));
}

function appendEmptyNote(doc: Document, container: HTMLElement, text: string): void {
  container.appendChild(makeEl(doc, 'p', 'panel-note', text));
}

// ── 各子视图渲染函数（可注入 doc 与容器独立测试） ─────────────────────────

export function renderShelves(doc: Document, container: HTMLElement, groups: unknown): void {
  resetNode(container);
  const rows = asArray(groups);
  if (rows.length === 0) {
    appendEmptyNote(doc, container, '当前书架暂无 active 知识分组。');
    return;
  }
  const table = makeEl(doc, 'table', 'brain-table');
  const thead = makeEl(doc, 'thead');
  const headRow = makeEl(doc, 'tr');
  // ≤4 列：名称 / 总数 / 互证 / 单源·无证据（第 4 列同时呈现单源与无证据两个计数）。
  for (const title of ['书架', '总数', '互证', '单源 / 无证据']) {
    headRow.appendChild(makeEl(doc, 'th', undefined, title));
  }
  thead.appendChild(headRow);
  table.appendChild(thead);

  const tbody = makeEl(doc, 'tbody');
  for (const item of rows) {
    const row = asRecord(item);
    const tr = makeEl(doc, 'tr');
    const label = str(row.label, str(row.shelf, '未知'));
    const shelf = str(row.shelf);
    tr.appendChild(makeEl(doc, 'td', undefined, shelf ? `${label}（${shelf}）` : label));
    tr.appendChild(makeEl(doc, 'td', undefined, String(num(row.count))));
    tr.appendChild(makeEl(doc, 'td', undefined, String(num(row.corroborated))));
    tr.appendChild(
      makeEl(doc, 'td', undefined, `${num(row.single_source)} / ${num(row.unsupported)}`),
    );
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
  container.appendChild(table);
}

export function summarizeLearningText(summary: unknown): string {
  const s = asRecord(summary);
  if (Object.keys(s).length === 0) return '学习摘要暂不可用（引擎摘要接口尚未返回数据）。';
  const corroborated = num(s.corroborated);
  const well = num(s.well_corroborated);
  const single = num(s.single_source);
  const unsupported = num(s.unsupported);
  const total = num(s.active_total ?? s.active_assertions);
  return `活跃知识 ${total} · 互证 ${corroborated + well}（强互证 ${well}）· 单源 ${single} · 无证据 ${unsupported}`;
}

export function renderLearningSummary(
  doc: Document,
  container: HTMLElement,
  summary: unknown,
): void {
  container.textContent = summarizeLearningText(summary);
}

export function renderInquiries(doc: Document, container: HTMLElement, items: unknown): void {
  resetNode(container);
  const rows = asArray(items);
  if (rows.length === 0) {
    appendEmptyNote(doc, container, '当前过滤条件下没有求知盲区记录。');
    return;
  }
  for (const item of rows) {
    const row = asRecord(item);
    const card = makeEl(doc, 'div', 'brain-card');
    const head = makeEl(doc, 'div', 'brain-card-head');
    appendBadge(doc, head, str(row.status, 'open'));
    head.appendChild(makeEl(doc, 'span', 'brain-card-meta', `命中 ${num(row.hit_count)} 次 · 优先级 ${num(row.priority).toFixed(1)}`));
    card.appendChild(head);
    card.appendChild(makeEl(doc, 'div', 'brain-card-title', str(row.query_text)));
    const resultId = str(row.result_knowledge_id);
    if (resultId) {
      card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `结果知识：${resultId}`));
    }
    const lastError = str(row.last_error);
    if (lastError) {
      card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `最近错误：${lastError}`));
    }
    container.appendChild(card);
  }
}

export function renderImmuneStats(doc: Document, container: HTMLElement, stats: unknown): void {
  resetNode(container);
  const s = asRecord(stats);
  const cards: Array<[string, string, string]> = [
    ['total', '总计', ''],
    ['deny', '拒绝', 'danger'],
    ['ask', '询问', 'warn'],
    ['warn', '警告', 'warn'],
    ['allow', '放行', 'ok'],
  ];
  for (const [key, label, tone] of cards) {
    const card = makeEl(doc, 'div', `brain-stat-card${tone ? ` ${tone}` : ''}`);
    card.appendChild(makeEl(doc, 'span', undefined, label));
    card.appendChild(makeEl(doc, 'strong', undefined, String(num(s[key]))));
    container.appendChild(card);
  }
}

export function renderImmuneEvents(doc: Document, container: HTMLElement, events: unknown): void {
  resetNode(container);
  const rows = asArray(events);
  if (rows.length === 0) {
    appendEmptyNote(doc, container, '免疫账本暂无事件记录。');
    return;
  }
  for (const item of rows) {
    const row = asRecord(item);
    const card = makeEl(doc, 'div', 'brain-card');
    const head = makeEl(doc, 'div', 'brain-card-head');
    const titleWrap = makeEl(doc, 'span', 'brain-card-title', str(row.tool_name, 'unknown-tool'));
    head.appendChild(titleWrap);
    appendBadge(doc, head, str(row.action, 'allow'));
    card.appendChild(head);

    card.appendChild(makeEl(doc, 'div', 'brain-card-meta', str(row.created_at)));
    const rules = asArray(row.rule_ids).map((r) => str(r)).filter(Boolean).join(', ');
    if (rules) {
      card.appendChild(makeEl(doc, 'div', 'brain-card-line muted', `规则：${rules}`));
    }
    card.appendChild(makeEl(doc, 'div', 'brain-card-line', str(row.reason)));
    const hint = str(row.fallback_hint);
    if (hint) {
      card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `降级/替代建议：${hint}`));
    }
    const sessionId = str(row.session_id);
    if (sessionId) {
      card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `会话：${sessionId}`));
    }
    card.appendChild(makeEl(doc, 'div', 'brain-card-meta', '脱敏参数：'));
    appendJsonPre(doc, card, row.args_redacted);
    container.appendChild(card);
  }
}

export function renderSkillsList(
  doc: Document,
  container: HTMLElement,
  items: unknown,
  selectedProcedureId: string | null = null,
  onSelect?: (procedureId: string) => void,
): void {
  resetNode(container);
  const rows = asArray(items);
  if (rows.length === 0) {
    appendEmptyNote(doc, container, '暂无已登记的程序技能。');
    return;
  }
  for (const item of rows) {
    const row = asRecord(item);
    const procedureId = str(row.procedure_id);
    const selected = selectedProcedureId !== null && procedureId === selectedProcedureId;
    const card = makeEl(doc, 'button', `brain-card clickable${selected ? ' selected' : ''}`);
    card.setAttribute('type', 'button');
    if (procedureId) card.setAttribute('data-procedure-id', procedureId);
    card.setAttribute('aria-pressed', String(selected));

    const head = makeEl(doc, 'div', 'brain-card-head');
    head.appendChild(makeEl(doc, 'span', 'brain-card-title', str(row.title, procedureId || '未命名技能')));
    appendBadge(doc, head, str(row.state, 'draft'));
    card.appendChild(head);

    card.appendChild(
      makeEl(
        doc,
        'div',
        'brain-card-meta',
        `通过 ${num(row.pass_count)} / 失败 ${num(row.fail_count)} · 影子匹配 ${num(row.shadow_match)}/${num(row.shadow_total)}`,
      ),
    );
    const hash = str(row.code_hash);
    card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `hash: ${hash.slice(0, 12) || '—'} · ${procedureId}`));
    if (onSelect && procedureId) {
      card.addEventListener('click', () => onSelect(procedureId));
    }
    container.appendChild(card);
  }
}

export function renderSkillRuns(doc: Document, container: HTMLElement, runs: unknown): void {
  resetNode(container);
  const rows = asArray(runs);
  if (rows.length === 0) {
    appendEmptyNote(doc, container, '暂无技能运行记录。');
    return;
  }
  for (const item of rows) {
    const row = asRecord(item);
    const card = makeEl(doc, 'div', 'brain-card');
    const head = makeEl(doc, 'div', 'brain-card-head');
    head.appendChild(makeEl(doc, 'span', 'brain-card-title', `${str(row.stage)} · ${str(row.procedure_id)}`));
    appendBadge(doc, head, row.passed === true ? 'allow' : 'deny');
    card.appendChild(head);
    card.appendChild(
      makeEl(doc, 'div', 'brain-card-meta', `${str(row.created_at)} · ${num(row.duration_ms)}ms · ${row.passed === true ? '通过' : '未通过'}`),
    );
    const error = str(row.error);
    if (error) card.appendChild(makeEl(doc, 'div', 'brain-card-line', `错误：${error}`));
    container.appendChild(card);
  }
}

export function renderJsonResult(
  doc: Document,
  container: HTMLElement,
  summaryText: string,
  value: unknown,
): void {
  resetNode(container);
  container.appendChild(makeEl(doc, 'div', 'panel-note', summaryText));
  appendJsonPre(doc, container, value);
}

export function renderSkillInvokeResult(
  doc: Document,
  container: HTMLElement,
  result: unknown,
): void {
  resetNode(container);
  const r = asRecord(result);
  const summary = summarizeInvokeResult(result);
  if (r.fallback_to_slow_path === true) {
    const alert = makeEl(doc, 'div', 'brain-fallback-alert', summary);
    alert.setAttribute('role', 'alert');
    container.appendChild(alert);
  } else {
    container.appendChild(makeEl(doc, 'div', 'panel-note', summary));
  }
  appendJsonPre(doc, container, r.output !== undefined ? r.output : r);
}

export function renderTimeline(
  doc: Document,
  revContainer: HTMLElement,
  depContainer: HTMLElement,
  data: unknown,
): void {
  resetNode(revContainer);
  resetNode(depContainer);
  const d = asRecord(data);
  const revisions = asArray(d.revisions);
  if (revisions.length === 0) {
    appendEmptyNote(doc, revContainer, '未找到该 knowledge_id 的修订记录。');
  } else {
    for (const item of revisions) {
      const row = asRecord(item);
      const card = makeEl(doc, 'div', 'brain-card');
      card.appendChild(
        makeEl(doc, 'div', 'brain-card-title', `修订 #${num(row.revision_no)} · ${str(row.title)}`),
      );
      const recordedTo = row.recorded_to ? str(row.recorded_to) : '至今有效';
      card.appendChild(
        makeEl(doc, 'div', 'brain-card-meta', `${str(row.recorded_from)} → ${recordedTo}`),
      );
      card.appendChild(
        makeEl(doc, 'div', 'brain-card-meta', `origin_trust: ${str(row.origin_trust)} · ${str(row.revision_id)}`),
      );
      card.appendChild(makeEl(doc, 'div', 'brain-card-line', str(row.summary_excerpt)));
      revContainer.appendChild(card);
    }
  }

  const deps = asArray(d.dependencies);
  if (deps.length === 0) {
    appendEmptyNote(doc, depContainer, '该对象没有登记的 cognitive_dependencies 依赖。');
    return;
  }
  for (const item of deps) {
    const row = asRecord(item);
    const card = makeEl(doc, 'div', 'brain-card');
    const head = makeEl(doc, 'div', 'brain-card-head');
    head.appendChild(makeEl(doc, 'span', 'brain-card-title', str(row.locator)));
    if (row.is_stale === true || num(row.is_stale) === 1) {
      head.appendChild(makeEl(doc, 'span', 'brain-badge danger brain-stale', '已过期 is_stale'));
    } else {
      head.appendChild(makeEl(doc, 'span', 'brain-badge ok', '依赖新鲜'));
    }
    card.appendChild(head);
    card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `类型：${str(row.dependency_type)}`));
    card.appendChild(makeEl(doc, 'div', 'brain-card-meta', `期望哈希：${str(row.expected_hash)}`));
    card.appendChild(
      makeEl(doc, 'div', 'brain-card-meta', `最近检查：${str(row.last_checked_at, '尚未检查')}`),
    );
    depContainer.appendChild(card);
  }
}

export function renderBlastRadius(doc: Document, container: HTMLElement, data: unknown): void {
  resetNode(container);
  const d = asRecord(data);
  const dependents = asArray(d.dependents);
  const locator = str(d.locator);
  if (dependents.length === 0) {
    appendEmptyNote(doc, container, locator ? `没有对象依赖 ${locator}。` : '未查询到受影响对象。');
    return;
  }
  for (const item of dependents) {
    const row = asRecord(item);
    const card = makeEl(doc, 'div', 'brain-card');
    const head = makeEl(doc, 'div', 'brain-card-head');
    head.appendChild(makeEl(doc, 'span', 'brain-card-title', str(row.knowledge_id)));
    appendBadge(doc, head, str(row.state, 'active'));
    card.appendChild(head);
    card.appendChild(makeEl(doc, 'div', 'brain-card-line', str(row.title)));
    container.appendChild(card);
  }
}

// ── 挂载控制器：事件绑定 + 按需加载（无 setInterval） ──────────────────────

export interface BrainWorkbenchOptions {
  doc?: Document;
  getSelectedId?: () => string | null;
}

let cleanupMountedBrain: (() => void) | null = null;
let brainMountedDoc: Document | null = null;
let activeSubtab: BrainSubtab = 'shelves';
let selectedProcedureId: string | null = null;
let lastSkillsItems: unknown[] = [];

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function isForbidden(error: unknown): boolean {
  return (error as { status?: number } | null)?.status === 403;
}

export function mountBrainWorkbench(options: BrainWorkbenchOptions = {}): void {
  const doc = options.doc ?? document;
  if (cleanupMountedBrain) {
    if (brainMountedDoc === doc) return;
    cleanupMountedBrain();
  }
  brainMountedDoc = doc;
  const cleanups: Array<() => void> = [];
  const getSelectedId = options.getSelectedId ?? (() => null);

  const byId = <T extends HTMLElement = HTMLElement>(id: string): T | null =>
    doc.getElementById(id) as T | null;

  const setStatus = (id: string, message: string, isError = false) => {
    const node = byId(id);
    if (!node) return;
    node.textContent = message;
    node.classList.toggle('error', isError);
  };

  const on = (id: string, type: string, handler: (ev: Event) => void) => {
    const node = byId(id);
    if (!node) return;
    node.addEventListener(type, handler);
    cleanups.push(() => node.removeEventListener(type, handler));
  };

  async function loadShelves(forceRefresh = false): Promise<void> {
    const box = byId('brain-shelves-box') ?? fallbackBox(doc);
    try {
      const data = await api<{ groups?: unknown; summary?: unknown }>(
        forceRefresh ? '/workbench/shelves?refresh=1' : '/workbench/shelves',
      );
      renderShelves(doc, box, data.groups);
      const summaryEl = byId('brain-learning-summary');
      if (summaryEl) renderLearningSummary(doc, summaryEl, data.summary);
    } catch (error) {
      renderShelves(doc, box, []);
      setStatus('brain-learning-status', `加载书架失败：${errorMessage(error)}`, true);
    }
  }

  async function loadInquiries(): Promise<void> {
    const filter = byId<HTMLSelectElement>('brain-inquiry-status-filter')?.value ?? '';
    const suffix = filter ? `?status=${encodeURIComponent(filter)}` : '';
    try {
      const data = await api<Record<string, unknown>>(`/workbench/inquiries${suffix}`);
      renderInquiries(doc, byId('brain-inquiries-list') ?? fallbackBox(doc), data.items);
      const counts = byId('brain-inquiry-counts');
      if (counts) {
        counts.textContent = `open ${num(data.open_count)} · 已解决 ${num(data.resolved_count)} · 未解决 ${num(data.unresolved_count)}`;
      }
    } catch (error) {
      setStatus('brain-inquiry-status', `加载求知队列失败：${errorMessage(error)}`, true);
    }
  }

  async function loadImmune(): Promise<void> {
    try {
      const data = await api<{ stats?: unknown; events?: unknown }>('/workbench/immune');
      renderImmuneStats(doc, byId('brain-immune-stats') ?? fallbackBox(doc), data.stats);
      renderImmuneEvents(doc, byId('brain-immune-events') ?? fallbackBox(doc), data.events);
      setStatus('brain-immune-status', '');
    } catch (error) {
      setStatus('brain-immune-status', `加载免疫账本失败：${errorMessage(error)}`, true);
    }
  }

  async function loadSkillRuns(): Promise<void> {
    try {
      const data = await api<{ items?: unknown }>('/workbench/skill-runs');
      renderSkillRuns(doc, byId('brain-skill-runs-list') ?? fallbackBox(doc), data.items);
    } catch (error) {
      renderSkillRuns(doc, byId('brain-skill-runs-list') ?? fallbackBox(doc), []);
      const list = byId('brain-skill-runs-list');
      if (list) list.appendChild(makeEl(doc, 'p', 'panel-note', `加载运行记录失败：${errorMessage(error)}`));
    }
  }

  function updateSkillSelectedNote(): void {
    const note = byId('brain-skill-selected-note');
    if (note) {
      note.textContent = selectedProcedureId
        ? `当前选中技能：${selectedProcedureId}`
        : '选择上方技能后可回放、晋升或调用。';
    }
  }

  async function loadSkills(): Promise<void> {
    const container = byId('brain-skills-list') ?? fallbackBox(doc);
    try {
      const data = await api<{ items?: unknown }>('/workbench/skills');
      lastSkillsItems = asArray(data.items);
      renderCurrentSkills(container);
      updateSkillSelectedNote();
    } catch (error) {
      renderSkillsList(doc, container, []);
      setStatus('brain-skill-action-status', `加载技能列表失败：${errorMessage(error)}`, true);
    }
  }

  function renderCurrentSkills(container: HTMLElement): void {
    renderSkillsList(doc, container, lastSkillsItems, selectedProcedureId, (id) => {
      selectedProcedureId = id;
      updateSkillSelectedNote();
      renderCurrentSkills(container);
    });
  }

  async function loadTimeline(): Promise<void> {
    const input = byId<HTMLInputElement>('brain-timeline-knowledge-id');
    const kid = (input?.value ?? '').trim();
    if (!kid) {
      setStatus('brain-timeline-status', '请输入 knowledge_id 或点击「填入当前选中」后查询。');
      return;
    }
    setStatus('brain-timeline-status', '正在加载时间线与依赖…');
    try {
      const data = await api<Record<string, unknown>>(
        `/workbench/timeline?knowledge_id=${encodeURIComponent(kid)}`,
      );
      renderTimeline(
        doc,
        byId('brain-timeline-revisions') ?? fallbackBox(doc),
        byId('brain-timeline-dependencies') ?? fallbackBox(doc),
        data,
      );
      const revCount = asArray(data.revisions).length;
      const depCount = asArray(data.dependencies).length;
      setStatus('brain-timeline-status', `已加载 ${revCount} 个修订、${depCount} 条依赖。`);
    } catch (error) {
      setStatus('brain-timeline-status', `查询时间线失败：${errorMessage(error)}`, true);
    }
  }

  async function loadBlastRadius(): Promise<void> {
    const input = byId<HTMLInputElement>('brain-blast-locator');
    const locator = (input?.value ?? '').trim();
    if (!locator) {
      setStatus('brain-blast-status', '请输入要查询影响面的依赖 locator。', true);
      return;
    }
    setStatus('brain-blast-status', '正在查询影响面…');
    try {
      const data = await api<Record<string, unknown>>(
        `/workbench/blast-radius?locator=${encodeURIComponent(locator)}`,
      );
      renderBlastRadius(doc, byId('brain-blast-result') ?? fallbackBox(doc), data);
      const count = asArray(data.dependents).length;
      setStatus('brain-blast-status', `locator「${locator}」共影响 ${count} 个对象。`);
    } catch (error) {
      setStatus('brain-blast-status', `查询影响面失败：${errorMessage(error)}`, true);
    }
  }

  async function loadForSubtab(subtab: BrainSubtab): Promise<void> {
    switch (subtab) {
      case 'shelves':
        await Promise.allSettled([loadShelves(), loadInquiries()]);
        return;
      case 'immune':
        await loadImmune();
        return;
      case 'skills':
        await Promise.allSettled([loadSkills(), loadSkillRuns()]);
        return;
      case 'timeline':
        await loadTimeline();
        return;
    }
  }

  // 1. 子 tab 切换按钮。
  Array.from(doc.querySelectorAll<HTMLButtonElement>('[data-brain-subtab]')).forEach((button) => {
    const initial = button.getAttribute('data-brain-subtab') as BrainSubtab;
    if (button.getAttribute('aria-selected') === 'true' && BRAIN_SUBTABS.includes(initial)) {
      activeSubtab = initial;
    }
    const handler = () => {
      const next = button.getAttribute('data-brain-subtab') as BrainSubtab;
      if (!BRAIN_SUBTABS.includes(next)) return;
      activeSubtab = next;
      switchBrainSubtab(doc, next);
      void loadForSubtab(next);
    };
    button.addEventListener('click', handler);
    cleanups.push(() => button.removeEventListener('click', handler));
  });
  switchBrainSubtab(doc, activeSubtab);

  // 2. 书架与盲区操作。
  on('brain-shelves-refresh', 'click', () => {
    void Promise.allSettled([loadShelves(true), loadInquiries()]);
  });
  on('brain-inquiries-refresh', 'click', () => {
    void loadInquiries();
  });
  on('brain-inquiry-status-filter', 'change', () => {
    void loadInquiries();
  });
  on('brain-inquiry-submit', 'click', () => {
    const input = byId<HTMLInputElement>('brain-inquiry-query-input');
    const query = (input?.value ?? '').trim();
    if (query.length < 2 || query.length > 500) {
      setStatus('brain-inquiry-status', '问题长度需在 2–500 字之间。', true);
      return;
    }
    setStatus('brain-inquiry-status', '正在提交求知问题…');
    void (async () => {
      try {
        await postJson('/workbench/inquiries', { query });
        if (input) input.value = '';
        setStatus('brain-inquiry-status', '已加入求知盲区队列。');
        await Promise.allSettled([loadInquiries(), loadShelves()]);
      } catch (error) {
        setStatus('brain-inquiry-status', `提交失败：${errorMessage(error)}`, true);
      }
    })();
  });
  on('brain-learning-run', 'click', () => {
    setStatus('brain-learning-status', '正在运行互证学习与求知周期（可能耗时数十秒）…');
    void (async () => {
      try {
        const data = await postJson<Record<string, unknown>>(
          '/learning/run',
          {},
          { timeoutMs: 120_000 },
        );
        const rec = asRecord(data.reconcile);
        let message = `互证学习完成：检查 ${num(rec.candidates_examined)} 对，新增证据 ${num(rec.evidence_links_added)}，互证主张 ${num(rec.corroborated_claims)}，提案 ${num(rec.workshop_proposals_created)}，LLM 调用 ${num(rec.llm_calls)}。`;
        if (data.curiosity && typeof data.curiosity === 'object') {
          const cur = asRecord(data.curiosity);
          message += ` 求知：处理 ${num(cur.examined)}，解决 ${num(cur.resolved)}，未解决 ${num(cur.unresolved)}。`;
        } else {
          message += ' 未配置 LLM 或未启用求知周期（curiosity=null）。';
        }
        setStatus('brain-learning-status', message);
        await Promise.allSettled([loadShelves(), loadInquiries()]);
      } catch (error) {
        const hint = isForbidden(error) ? '（需要 Admin 权限运行互证学习）' : '';
        setStatus('brain-learning-status', `运行互证学习失败：${errorMessage(error)}${hint}`, true);
      }
    })();
  });

  // 3. 免疫账本刷新。
  on('brain-immune-refresh', 'click', () => {
    void loadImmune();
  });

  // 4. 技能锻造操作。
  on('brain-skills-refresh', 'click', () => {
    void Promise.allSettled([loadSkills(), loadSkillRuns()]);
  });
  on('brain-skill-replay', 'click', () => {
    if (!selectedProcedureId) {
      setStatus('brain-skill-action-status', '请先在列表中选择要回放（Replay）的技能。', true);
      return;
    }
    const procedureId = selectedProcedureId;
    setStatus('brain-skill-action-status', `正在沙箱回放 ${procedureId}…`);
    void (async () => {
      try {
        const data = await postJson<Record<string, unknown>>(
          '/skills/replay',
          { procedure_id: procedureId },
          { timeoutMs: 120_000 },
        );
        setStatus('brain-skill-action-status', `回放完成：通过 ${num(data.passed_cases)}/${num(data.total_cases)}，状态 ${str(data.state)}。`);
        renderJsonResult(
          doc,
          byId('brain-skill-action-output') ?? fallbackBox(doc),
          `Replay 结果（${str(data.state)}）`,
          data,
        );
        await Promise.allSettled([loadSkills(), loadSkillRuns()]);
      } catch (error) {
        setStatus('brain-skill-action-status', `回放失败：${errorMessage(error)}`, true);
      }
    })();
  });
  on('brain-skill-promote', 'click', () => {
    if (!selectedProcedureId) {
      setStatus('brain-skill-action-status', '请先选择要晋升（Promote）的技能。', true);
      return;
    }
    const approvedBy = (byId<HTMLInputElement>('brain-skill-approved-by')?.value ?? '').trim();
    if (!approvedBy) {
      setStatus('brain-skill-action-status', '请填写 approved_by 审批人。', true);
      return;
    }
    const procedureId = selectedProcedureId;
    setStatus('brain-skill-action-status', `正在提交晋升审批（approved_by=${approvedBy}）…`);
    void (async () => {
      try {
        const data = await postJson<Record<string, unknown>>(
          '/skills/promote',
          { procedure_id: procedureId, approved_by: approvedBy },
          { timeoutMs: 120_000 },
        );
        setStatus('brain-skill-action-status', `晋升成功，当前状态：${str(data.state)}。`);
        renderJsonResult(
          doc,
          byId('brain-skill-action-output') ?? fallbackBox(doc),
          `Promote 结果（${str(data.state)}）`,
          data,
        );
        await Promise.allSettled([loadSkills(), loadSkillRuns()]);
      } catch (error) {
        if (isForbidden(error)) {
          setStatus('brain-skill-action-status', '需要 Admin 权限审批晋升', true);
        } else {
          setStatus('brain-skill-action-status', `晋升失败：${errorMessage(error)}`, true);
        }
      }
    })();
  });
  on('brain-skill-invoke', 'click', () => {
    if (!selectedProcedureId) {
      setStatus('brain-skill-action-status', '请先选择要调用（Invoke）的技能。', true);
      return;
    }
    const rawParams = (byId<HTMLTextAreaElement>('brain-skill-params')?.value ?? '{}').trim();
    let params: unknown;
    try {
      params = rawParams ? JSON.parse(rawParams) : {};
    } catch {
      setStatus('brain-skill-action-status', '参数不是合法 JSON，请检查后再调用。', true);
      return;
    }
    const procedureId = selectedProcedureId;
    setStatus('brain-skill-action-status', `正在调用 ${procedureId}…`);
    void (async () => {
      try {
        const data = await postJson<Record<string, unknown>>(
          '/skills/invoke',
          { procedure_id: procedureId, params },
          { timeoutMs: 60_000 },
        );
        const summary = summarizeInvokeResult(data);
        setStatus('brain-skill-action-status', summary, data.fallback_to_slow_path === true);
        renderSkillInvokeResult(
          doc,
          byId('brain-skill-action-output') ?? fallbackBox(doc),
          data,
        );
        await Promise.allSettled([loadSkills(), loadSkillRuns()]);
      } catch (error) {
        setStatus('brain-skill-action-status', `调用请求失败：${errorMessage(error)}`, true);
      }
    })();
  });

  // 5. 时间线与影响面。
  on('brain-timeline-use-selected', 'click', () => {
    const id = getSelectedId() ?? '';
    const input = byId<HTMLInputElement>('brain-timeline-knowledge-id');
    if (input) input.value = id;
    if (!id) {
      setStatus('brain-timeline-status', '当前没有选中的知识对象，请先在检索结果或宇宙中选中一条知识。', true);
      return;
    }
    void loadTimeline();
  });
  on('brain-timeline-query', 'click', () => {
    void loadTimeline();
  });
  on('brain-timeline-refresh', 'click', () => {
    const input = byId<HTMLInputElement>('brain-timeline-knowledge-id');
    if (input && !(input.value ?? '').trim()) {
      const selected = getSelectedId();
      if (selected) input.value = selected;
    }
    void loadTimeline();
  });
  on('brain-blast-query', 'click', () => {
    void loadBlastRadius();
  });

  const onBeforeUnload = () => stopBrainWorkbench();
  const win = doc.defaultView;
  win?.addEventListener('beforeunload', onBeforeUnload);
  cleanups.push(() => win?.removeEventListener('beforeunload', onBeforeUnload));

  cleanupMountedBrain = () => {
    for (const dispose of cleanups.splice(0).reverse()) dispose();
    cleanupMountedBrain = null;
    brainMountedDoc = null;
  };

  // 注册给外部 refreshBrainWorkbench 使用的加载器闭包。
  brainLoader = (subtab?: BrainSubtab) => loadForSubtab(subtab ?? activeSubtab);
}

function fallbackBox(doc: Document): HTMLElement {
  return doc.createElement('div');
}

let brainLoader: ((subtab?: BrainSubtab) => Promise<void>) | null = null;

/** 供 main.ts 在打开「第三大脑」左栏 tab 时触发当前子视图加载。 */
export async function refreshBrainWorkbench(subtab?: BrainSubtab): Promise<void> {
  if (!brainLoader && typeof document !== 'undefined') {
    mountBrainWorkbench();
  }
  await brainLoader?.(subtab);
}

export function stopBrainWorkbench(): void {
  cleanupMountedBrain?.();
  brainLoader = null;
}
