import { test, before, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, writeFileSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const here = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(here, '..');
const tscBin = join(webDir, 'node_modules', '.bin', 'tsc');
const require = createRequire(import.meta.url);
const indexHtml = readFileSync(join(webDir, 'index.html'), 'utf8');

const REQUIRED_IDS = [
  'search-form', 'search-input', 'search-submit', 'import-open-button',
  'health-dot', 'health-text', 'scope-select',
  'workbench-left', 'results', 'load-more', 'search-retry-button',
  'left-tab-search', 'left-tab-review', 'left-tab-governance', 'left-tab-jobs', 'left-tab-harness', 'left-tab-brain',
  'review-scope-note', 'review-list', 'review-empty', 'refresh-due-button',
  'workbench-proposal-list',
  'jobs-list', 'jobs-status-note', 'refresh-jobs-button',
  'captures-list', 'harness-decision-summary', 'consolidate-dry-run-button', 'consolidate-run-button', 'harness-status',
  'universe', 'canvas', 'universe-list', 'list-view-button', 'center-document-view', 'reader-stage', 'center-doc-back',
  'inspector-drawer', 'governance-detail-panel', 'changeset-panel', 'memory-action-status',
  'rank-explanation', 'feedback-helpful', 'feedback-unhelpful', 'feedback-applied', 'feedback-correct',
  'recall-dormant', 'recall-retire', 'recall-resume', 'recall-restore',
  'import-dialog', 'import-form', 'import-filename', 'import-text', 'import-submit-button', 'import-close-button',
  'demo-load-button', 'import-progress', 'welcome', 'welcome-demo-button', 'welcome-import-button',
  'detail-read-source', 'detail-state', 'detail-validity', 'detail-recall-status',
];

const WORKBENCH_TABS = ['search', 'review', 'governance', 'jobs', 'harness', 'brain'];

function camelCase(name) {
  return name.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
}

class FakeClassList {
  constructor(el) { this.el = el; }
  get set() { return new Set((this.el._className || '').split(/\s+/).filter(Boolean)); }
  save(s) { this.el._className = [...s].join(' '); }
  add(...names) { const s = this.set; names.forEach((n) => s.add(n)); this.save(s); }
  remove(...names) { const s = this.set; names.forEach((n) => s.delete(n)); this.save(s); }
  contains(name) { return this.set.has(name); }
  toggle(name, force) {
    const s = this.set;
    const next = force === undefined ? !s.has(name) : Boolean(force);
    if (next) s.add(name); else s.delete(name);
    this.save(s);
    return next;
  }
}

function matchesSimple(el, selector) {
  if (!el || el.tagName === '#text') return false;
  selector = selector.trim();
  if (selector.startsWith('.')) return el.classList.contains(selector.slice(1));
  const attrMatch = /^\[([^\]=]+)(?:="([^"]*)")?\]$/.exec(selector);
  if (attrMatch) {
    const attr = attrMatch[1];
    const val = el.getAttribute(attr);
    return val !== null && val !== undefined && (attrMatch[2] === undefined || String(val) === attrMatch[2]);
  }
  const compound = /^([a-zA-Z0-9-]+)?(?:\.([a-zA-Z0-9_-]+))?$/.exec(selector);
  if (compound) {
    if (compound[1] && el.tagName !== compound[1].toLowerCase()) return false;
    if (compound[2] && !el.classList.contains(compound[2])) return false;
    return Boolean(compound[1] || compound[2]);
  }
  return false;
}

class FakeElement {
  constructor(tagName, doc) {
    this.tagName = tagName.toLowerCase();
    this.ownerDocument = doc;
    this.parentNode = null;
    this.children = [];
    this._className = '';
    this._text = '';
    this.attributes = {};
    this.dataset = {};
    this.listeners = {};
    this.style = {};
    this.disabled = false;
    this.value = '';
    this.classList = new FakeClassList(this);
  }
  get className() { return this._className; }
  set className(value) { this._className = String(value); }
  get id() { return this.attributes.id || ''; }
  set id(value) { this.attributes.id = String(value); }
  get textContent() {
    return this._text + this.children.map((c) => c.textContent).join('');
  }
  set textContent(value) {
    this._text = value === undefined || value === null ? '' : String(value);
    this.children = [];
  }
  set innerHTML(value) { this._html = String(value); this.children = []; this._text = ''; }
  get innerHTML() { return this._html || ''; }
  append(...nodes) {
    for (const node of nodes) {
      const child = typeof node === 'string' ? this.ownerDocument.createTextNode(node) : node;
      if (child.parentNode) child.parentNode.removeChild(child);
      child.parentNode = this;
      this.children.push(child);
    }
  }
  appendChild(node) { this.append(node); return node; }
  removeChild(node) {
    const i = this.children.indexOf(node);
    if (i >= 0) this.children.splice(i, 1);
    node.parentNode = null;
    return node;
  }
  replaceChildren(...nodes) {
    this.children.forEach((c) => { c.parentNode = null; });
    this.children = [];
    this._text = '';
    this.append(...nodes);
  }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name.startsWith('data-')) this.dataset[camelCase(name.slice(5))] = String(value);
  }
  getAttribute(name) {
    if (name in this.attributes) return this.attributes[name];
    if (name.startsWith('data-') && camelCase(name.slice(5)) in this.dataset) return this.dataset[camelCase(name.slice(5))];
    return null;
  }
  removeAttribute(name) { delete this.attributes[name]; }
  addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
  removeEventListener(type, fn) { this.listeners[type] = (this.listeners[type] || []).filter((f) => f !== fn); }
  dispatchEvent(event) {
    if (!event.target) event.target = this;
    for (const fn of this.listeners[event.type] || []) fn.call(this, event);
    return true;
  }
  click() {
    if (this.disabled) return;
    this.dispatchEvent({ type: 'click', target: this, preventDefault() {} });
  }
  focus() { this.ownerDocument.activeElement = this; }
  matches(selector) { return matchesSimple(this, selector); }
  closest(selector) {
    let cur = this;
    while (cur && cur.tagName !== '#text') {
      if (cur.matches(selector)) return cur;
      cur = cur.parentNode;
    }
    return null;
  }
  _descendants(out = []) {
    for (const c of this.children) {
      if (c.tagName !== '#text') { out.push(c); c._descendants(out); }
    }
    return out;
  }
  querySelectorAll(selector) {
    const parts = selector.trim().split(/\s+/);
    return this._descendants().filter((el) => {
      if (!matchesSimple(el, parts[parts.length - 1])) return false;
      let ancestor = el.parentNode;
      for (let i = parts.length - 2; i >= 0; i--) {
        while (ancestor && !matchesSimple(ancestor, parts[i])) ancestor = ancestor.parentNode;
        if (!ancestor) return false;
        ancestor = ancestor.parentNode;
      }
      return true;
    });
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  scrollIntoView() {}
}

class FakeDocument {
  constructor(html) {
    this.byId = new Map();
    this.duplicateIds = [];
    this.documentElement = new FakeElement('html', this);
    this.body = new FakeElement('body', this);
    this.documentElement.append(this.body);
    this.activeElement = this.body;
    this.parse(html);
  }
  createElement(tag) { return new FakeElement(tag, this); }
  createTextNode(text) {
    const node = new FakeElement('#text', this);
    node._text = text;
    return node;
  }
  getElementById(id) { return this.byId.get(id) || null; }
  querySelectorAll(selector) { return this.body.querySelectorAll(selector); }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  parse(html) {
    const voidTags = new Set(['meta', 'link', 'input', 'br', 'hr', 'img']);
    const stack = [this.body];
    const tagRe = /(<\/?[a-zA-Z][\w-]*(?:\s+[a-zA-Z_:][\w:.-]*(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*\s*\/?>)|([^<]+)/g;
    let match;
    while ((match = tagRe.exec(html))) {
      if (match[2]) {
        const text = match[2].replace(/\s+/g, ' ').trim();
        if (text) stack[stack.length - 1].append(this.createTextNode(text));
        continue;
      }
      const raw = match[1];
      if (raw.startsWith('</')) { stack.pop(); continue; }
      const tagMatch = /^<([a-zA-Z][\w-]*)/.exec(raw);
      if (!tagMatch) continue;
      const tag = tagMatch[1].toLowerCase();
      if (tag === 'script' || tag === 'style') {
        // Skip script/style content up to closing tag.
        const closeRe = new RegExp(`</${tag}>`, 'g');
        closeRe.lastIndex = tagRe.lastIndex;
        const end = closeRe.exec(html);
        if (end) tagRe.lastIndex = closeRe.lastIndex;
        continue;
      }
      const el = new FakeElement(tag, this);
      const attrRe = /([a-zA-Z_:][\w:.-]*)(?:\s*=\s*("([^"]*)"|'([^']*)'|([^\s>]+)))?/g;
      const attrsText = raw.slice(tagMatch[0].length, raw.endsWith('/>') ? raw.length - 2 : raw.length - 1);
      let am;
      while ((am = attrRe.exec(attrsText))) {
        const name = am[1];
        const val = am[3] ?? am[4] ?? am[5] ?? '';
        el.setAttribute(name, val);
        if (name === 'class') el.className = val;
        if (name === 'value') el.value = val;
        if (name === 'type') el.type = val;
      }
      if (el.id) {
        if (this.byId.has(el.id)) this.duplicateIds.push(el.id);
        else this.byId.set(el.id, el);
      }
      stack[stack.length - 1].append(el);
      if (!voidTags.has(tag) && !raw.endsWith('/>')) stack.push(el);
    }
  }
}

let workbenchLayout;
let searchMod;
let detailMod;
let documentsMod;
let stateMod;
let presentMod;

function makeResponse(body, ok = true, status = 200) {
  return {
    ok,
    status,
    json: async () => body,
  };
}

let fetchImpl;
let windowEvents;
let toastCalls;

before(() => {
  const outDir = mkdtempSync(join(tmpdir(), 'gswiki-layout-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  try {
    execFileSync(tscBin, [
      join(webDir, 'src', 'workbench-layout.ts'),
      join(webDir, 'src', 'search.ts'),
      join(webDir, 'src', 'detail.ts'),
      join(webDir, 'src', 'documents.ts'),
      '--target', 'ES2022',
      '--module', 'CommonJS',
      '--moduleResolution', 'node',
      '--esModuleInterop',
      '--skipLibCheck',
      '--outDir', outDir,
    ], { cwd: webDir, stdio: 'pipe' });
  } catch (err) {
    // 旧 splat-renderer 的 three/addons 需要 bundler 解析；仅放行这一条无关类型解析诊断，其余编译错误照常失败。
    const diagnostics = String(err.stdout?.toString() || '');
    const lines = diagnostics.split('\n').filter((line) => /error TS/.test(line));
    const onlyThreeAddon = lines.length > 0 && lines.every((line) => line.includes('TS2307') && line.includes('three/addons/'));
    if (!onlyThreeAddon || !existsSync(join(outDir, 'search.js'))) {
      throw new Error(`目标模块编译失败（RED）: ${diagnostics || err.message}`);
    }
  }
  for (const file of ['workbench-layout.js', 'search.js', 'state.js']) {
    assert.ok(existsSync(join(outDir, file)), `编译产物缺失 ${file}`);
  }
  workbenchLayout = require(join(outDir, 'workbench-layout.js'));
  searchMod = require(join(outDir, 'search.js'));
  detailMod = require(join(outDir, 'detail.js'));
  documentsMod = require(join(outDir, 'documents.js'));
  stateMod = require(join(outDir, 'state.js'));
  presentMod = require(join(outDir, 'present.js'));
});

beforeEach(() => {
  const doc = new FakeDocument(indexHtml);
  globalThis.document = doc;
  windowEvents = [];
  toastCalls = [];
  globalThis.CustomEvent = globalThis.CustomEvent || class CustomEvent {
    constructor(type, init = {}) { this.type = type; this.detail = init.detail; }
  };
  globalThis.window = {
    setTimeout,
    clearTimeout,
    location: { search: '' },
    matchMedia: () => ({ matches: false }),
    dispatchEvent: (event) => { windowEvents.push(event); return true; },
    addEventListener: () => {},
  };
  globalThis.fetch = (...args) => fetchImpl(...args);
  const { state, hooks } = stateMod;
  Object.assign(state, {
    query: '', items: [], outcome: null, operations: [], kind: 'all',
    selectedId: null, detail: null, evidence: [], requestSequence: 0,
    memoryScope: null, leftTab: 'search', reviewDrafts: {},
  });
  state.scene = { operation_id: '', snapshot_id: '', splat_count: 0, edge_count: 0, projection: 'deterministic_search_slice_v2', splats: [], edges: [] };
  hooks.selectKnowledge = () => {};
  hooks.renderAudit = () => {};
  stateMod.element('toast').classList.add('hidden');
});

function item(id, overrides = {}) {
  return {
    knowledge_id: id,
    revision_id: `rev-${id}`,
    kind: 'concept',
    title: `标题 ${id}`,
    summary: `摘要 ${id}`,
    grounding: 'single_source',
    recall_status: 'active',
    direct_relevance: 0.7,
    match_routes: ['lexical'],
    ...overrides,
  };
}

function outcomeFor(items, overrides = {}) {
  return {
    operation_id: 'op-1',
    decision_id: 'dec-1',
    snapshot_id: 'snap-1',
    slice: { items, next_cursor: null, coverage: { returned: items.length, omitted: 0, complete: true } },
    candidate_root: { hash: 'c' },
    fusion_root: { hash: 'f' },
    trace: { stages: [{ stage: 'lexical', sequence: 0, input_count: 1, output_count: items.length, rejected_count: 0 }] },
    audit_status: 'ok',
    cache: 'miss',
    ...overrides,
  };
}

test('index.html contains all fixed contract ids and all static element() references exactly once', () => {
  for (const id of REQUIRED_IDS) {
    const count = (indexHtml.match(new RegExp(`id="${id}"`, 'g')) || []).length;
    assert.equal(count, 1, `DOM id #${id} 应恰好出现一次，实际 ${count}`);
  }
  const doc = new FakeDocument(indexHtml);
  assert.deepEqual(doc.duplicateIds, [], `存在重复 id: ${doc.duplicateIds.join(',')}`);

  const files = ['main.ts', 'ops.ts', 'workshop.ts', 'detail.ts', 'documents.ts', 'search.ts', 'settings.ts', 'state.ts'];
  for (const file of files) {
    const source = readFileSync(join(webDir, 'src', file), 'utf8');
    const re = /element(?:<[^>]+>)?\(\s*'([^']+)'\s*\)/g;
    let m;
    while ((m = re.exec(source))) {
      const id = m[1];
      if (id.includes('${')) continue;
      assert.ok(doc.getElementById(id), `${file} 引用的 #${id} 必须存在于 index.html`);
    }
  }
});

test('left tab switch only changes leftTab, hidden panels and aria-selected, preserving query/selectedId/reviewDrafts', () => {
  const { state } = stateMod;
  state.query = '保留的查询';
  state.selectedId = 'kn-selected';
  state.reviewDrafts = { p1: '未提交审核意见' };
  const beforeDrafts = JSON.stringify(state.reviewDrafts);
  const beforeQuery = state.query;
  const beforeSelected = state.selectedId;

  const doc = document;
  for (const tab of ['review', 'governance', 'jobs', 'harness', 'search', 'brain']) {
    workbenchLayout.switchLeftTab(state, tab, doc);
    assert.equal(state.leftTab, tab);
    for (const name of WORKBENCH_TABS) {
      assert.equal(doc.getElementById(`left-tab-${name}`).classList.contains('hidden'), name !== tab, `panel ${name}`);
    }
    const buttons = doc.querySelectorAll('[data-workbench-tab]');
    assert.equal(buttons.length, 6, '应有 6 个左栏 tab 按钮');
    for (const btn of buttons) {
      assert.equal(btn.getAttribute('aria-selected'), String(btn.getAttribute('data-workbench-tab') === tab));
    }
    assert.equal(state.query, beforeQuery);
    assert.equal(state.selectedId, beforeSelected);
    assert.equal(JSON.stringify(state.reviewDrafts), beforeDrafts);
  }
});

test('floating panels open via tabs, coexist on desktop and close without losing query or selection', () => {
  const { state } = stateMod;
  const doc = document;
  assert.equal(doc.getElementById('workbench-left').classList.contains('hidden'), true, '初始左侧浮窗收起，知识宇宙完整展示');
  assert.equal(doc.getElementById('inspector-drawer').classList.contains('hidden'), true, '初始详情浮窗收起');
  state.query = '浮窗查询';
  state.selectedId = 'kn-keep';
  state.detail = { knowledge_id: 'kn-keep' };
  state.reviewDrafts = { p1: '草稿保留' };

  stateMod.showLeftPanel('review', doc);
  assert.equal(doc.getElementById('workbench-left').classList.contains('hidden'), false);
  assert.equal(doc.getElementById('left-tab-review').classList.contains('hidden'), false);
  assert.equal(doc.getElementById('left-tab-search').classList.contains('hidden'), true);

  stateMod.showDrawer('inspector', doc);
  assert.equal(doc.getElementById('inspector-drawer').classList.contains('hidden'), false);
  assert.equal(doc.getElementById('workbench-left').classList.contains('hidden'), false, '桌面详情浮窗与结果/复习浮窗可并存');

  stateMod.closeDrawer('inspector', doc);
  assert.equal(doc.getElementById('inspector-drawer').classList.contains('hidden'), true, '详情浮窗关闭按钮真正隐藏窗口');
  assert.equal(state.selectedId, 'kn-keep');
  assert.equal(state.detail.knowledge_id, 'kn-keep');

  stateMod.closeDrawer('workbench-left', doc);
  assert.equal(doc.getElementById('workbench-left').classList.contains('hidden'), true, '左侧浮窗关闭按钮隐藏窗口');
  assert.equal(state.query, '浮窗查询');
  assert.equal(state.reviewDrafts.p1, '草稿保留');

  stateMod.showLeftPanel('search', doc);
  stateMod.showDrawer('inspector', doc);
  stateMod.showDrawer(null, doc);
  assert.equal(doc.getElementById('workbench-left').classList.contains('hidden'), true);
  assert.equal(doc.getElementById('inspector-drawer').classList.contains('hidden'), true);
});

test('memoryScopeForValue maps explicit select values and never infers automatically', () => {
  assert.equal(workbenchLayout.memoryScopeForValue('legacy'), null);
  assert.deepEqual(workbenchLayout.memoryScopeForValue('global'), { scope_type: 'global', scope_id: '' });
  assert.deepEqual(workbenchLayout.memoryScopeForValue('harness:workbench'), { scope_type: 'harness', scope_id: 'workbench' });
});

test('no-WebGL mode marks body.no-webgl, hides scene-tools and renders same items into universe-list with shared selection', () => {
  const { state, hooks } = stateMod;
  const doc = document;
  assert.equal(doc.body.classList.contains('no-webgl'), false);
  const showList = workbenchLayout.applyListViewMode({ webglReady: false, listRequested: false, doc });
  assert.equal(showList, true);
  assert.equal(doc.body.classList.contains('no-webgl'), true);
  assert.equal(doc.getElementById('universe-list').classList.contains('hidden'), false);
  for (const tools of doc.querySelectorAll('.scene-tools')) {
    assert.equal(tools.classList.contains('hidden'), true, 'scene-tools 应带 hidden class');
  }

  state.items = [item('a'), item('b', { grounding: 'confirmed', recall_status: 'dormant' })];
  state.kind = 'all';
  state.query = '保留查询';
  const selected = [];
  hooks.selectKnowledge = (id) => selected.push(id);
  searchMod.renderResults();

  const leftCards = doc.getElementById('results').querySelectorAll('[data-knowledge-id]');
  const universeCards = doc.getElementById('universe-list').querySelectorAll('[data-knowledge-id]');
  assert.deepEqual(universeCards.map((c) => c.getAttribute('data-knowledge-id')), state.items.map((i) => i.knowledge_id));
  assert.deepEqual(leftCards.map((c) => c.getAttribute('data-knowledge-id')), universeCards.map((c) => c.getAttribute('data-knowledge-id')));

  universeCards[1].click();
  assert.deepEqual(selected, ['b'], '列表卡点击应走同一个 selectKnowledge hook');

  // 卡片有文字 badge 和可展开 rank-why，且 aria-selected 与选中态同步。
  state.selectedId = 'b';
  searchMod.renderResults();
  const cards = doc.getElementById('results').querySelectorAll('.result-card');
  assert.equal(cards[1].getAttribute('aria-selected'), 'true');
  const badges = cards[1].querySelectorAll('[data-badge]');
  assert.ok(badges.some((b) => b.textContent.includes('交叉佐证') || b.textContent.includes('用户确认')), '应有 grounding 中文 badge');
  assert.ok(badges.some((b) => b.textContent.includes('休眠')), '应有召回状态文字 badge');
  assert.ok(cards[0].querySelector('details.rank-why'), '每张结果卡应有 details.rank-why');
  assert.equal(cards[0].querySelectorAll('.rank-row').length, 6, '排名解释 6 行');

  // 即使 WebGL 可用也可切回画布视图。
  workbenchLayout.applyListViewMode({ webglReady: true, listRequested: true, doc });
  assert.equal(doc.getElementById('universe-list').classList.contains('hidden'), false);
  workbenchLayout.applyListViewMode({ webglReady: true, listRequested: false, doc });
  assert.equal(doc.getElementById('universe-list').classList.contains('hidden'), true);
});

test('searchApi includes memory_scope only when state.memoryScope is non-null', async () => {
  const { state } = stateMod;
  const bodies = [];
  fetchImpl = async (url, init) => {
    bodies.push(JSON.parse(init.body));
    return makeResponse(outcomeFor([]));
  };
  state.memoryScope = null;
  await searchMod.searchApi('alpha');
  state.memoryScope = { scope_type: 'harness', scope_id: 'workbench' };
  await searchMod.searchApi('alpha', 'cursor-1');
  assert.equal('memory_scope' in bodies[0], false);
  assert.deepEqual(bodies[1].memory_scope, { scope_type: 'harness', scope_id: 'workbench' });
  assert.equal(bodies[1].cursor, 'cursor-1');
});

test('empty search keeps query, renders advice + 3 action buttons, and dispatches gswiki:search-rendered with empty ids', async () => {
  const { state } = stateMod;
  state.query = '不存在的词';
  state.memoryScope = { scope_type: 'global', scope_id: '' };
  fetchImpl = async (url) => {
    if (String(url).includes('/scene/')) return makeResponse({ operation_id: 'op-1', snapshot_id: 'snap-1', splat_count: 0, edge_count: 0, splats: [], edges: [] });
    return makeResponse(outcomeFor([]));
  };
  await searchMod.runSearch();
  assert.equal(state.query, '不存在的词');
  assert.equal(state.items.length, 0);
  const results = document.getElementById('results');
  assert.ok(results.textContent.includes('未指定') === false && results.textContent.includes('全局范围'), results.textContent);
  const actionBtns = results.querySelectorAll('[data-empty-action]');
  assert.deepEqual(actionBtns.map((b) => b.getAttribute('data-empty-action')).sort(), ['clear_filters', 'import', 'shorten_query']);

  const rendered = windowEvents.filter((e) => e.type === 'gswiki:search-rendered');
  assert.ok(rendered.length >= 1, '应派发 gswiki:search-rendered');
  const last = rendered[rendered.length - 1];
  assert.deepEqual(last.detail.ids, []);
  assert.equal(last.detail.operationId, 'op-1');
  assert.equal(last.detail.decisionId, 'dec-1');
  assert.deepEqual(last.detail.memoryScope, { scope_type: 'global', scope_id: '' });

  // 清除筛选动作只清筛选不清 query。
  state.kind = 'concept';
  results.querySelector('[data-empty-action="clear_filters"]').click();
  assert.equal(state.kind, 'all');
  assert.equal(state.query, '不存在的词');
});

test('failed search preserves existing #results DOM, state.items and query, and retry button re-runs runSearch', async () => {
  const { state } = stateMod;
  const oldItems = [item('old-1'), item('old-2')];
  state.items = oldItems;
  state.outcome = outcomeFor(oldItems, { operation_id: 'op-old', decision_id: null });
  state.kind = 'all';
  searchMod.renderResults();
  const results = document.getElementById('results');
  const beforeChildren = [...results.children];
  const retryButton = document.getElementById('search-retry-button');
  assert.equal(retryButton.classList.contains('hidden'), true);

  state.query = '新的失败查询';
  let calls = 0;
  fetchImpl = async () => { calls += 1; throw new Error('网络连接中断'); };
  await searchMod.runSearch();

  assert.equal(state.items, oldItems, '失败不得替换 state.items 引用');
  assert.equal(state.query, '新的失败查询');
  assert.deepEqual(results.children, beforeChildren, '失败不得清空或替换 #results 已有 DOM');
  assert.equal(retryButton.classList.contains('hidden'), false, '失败应显示重试按钮');

  // 重试成功后恢复
  const recovered = [item('new-1')];
  fetchImpl = async (url) => {
    calls += 1;
    if (String(url).includes('/scene/')) return makeResponse({ operation_id: 'op-2', snapshot_id: 'snap-2', splat_count: 1, edge_count: 0, splats: [], edges: [] });
    return makeResponse(outcomeFor(recovered, { operation_id: 'op-2', decision_id: 'dec-2' }));
  };
  retryButton.click();
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.ok(calls >= 2, '点击重试按钮应重新发起请求');
  assert.equal(state.items.length, 1);
  assert.equal(state.items[0].knowledge_id, 'new-1');
});

test('new search does not clear selectedId/detail when selected object remains or disappears from results', async () => {
  const { state } = stateMod;
  state.selectedId = 'keep-me';
  state.detail = { knowledge_id: 'keep-me', marker: true };
  state.query = '查询';
  state.kind = 'all';
  const keepItem = item('keep-me');
  fetchImpl = async (url) => {
    if (String(url).includes('/scene/')) return makeResponse({ operation_id: 'op-k', snapshot_id: 's', splat_count: 1, edge_count: 0, splats: [], edges: [] });
    return makeResponse(outcomeFor([keepItem]));
  };
  const refreshed = [];
  stateMod.hooks.selectKnowledge = (id) => refreshed.push(id);
  await searchMod.runSearch();
  assert.equal(state.selectedId, 'keep-me');
  assert.deepEqual(refreshed, ['keep-me'], '选中项仍在新结果中时应刷新详情');

  document.getElementById('inspector-drawer').classList.add('hidden');
  state.selectedId = 'not-in-results';
  state.detail = { knowledge_id: 'not-in-results', marker: true };
  await searchMod.runSearch();
  assert.equal(state.selectedId, 'not-in-results', '不在新结果中也保留当前选中详情');
  assert.equal(state.detail.knowledge_id, 'not-in-results');
  assert.equal(document.getElementById('inspector-drawer').classList.contains('hidden'), true, '用户已收起的详情浮窗不被后台刷新强行弹出');
});

test('detail helper mappings: lifecycle Chinese and rankExplanation rows stay factual', () => {
  assert.ok(presentMod.lifecycleLabel('active').length > 0);
  assert.equal(presentMod.lifecycleLabel('active').includes('已核验'), false);
  const rows = presentMod.rankExplanation({});
  assert.equal(rows.length, 6);
  for (const row of rows) assert.equal(row.value, '未提供');
});

test('detail renders Chinese lifecycle, validity, redirect and 6 rank rows; source 404 keeps visible disabled button with reason', async () => {
  const { state } = stateMod;
  state.query = '详情期间查询不变';
  state.items = [item('old-id', { recall_status: 'dormant', grounding: 'single_source' })];
  fetchImpl = async (url) => {
    const text = String(url);
    if (text.includes('/canonical/')) {
      return makeResponse({
        knowledge_id: 'new-id',
        kind: 'concept',
        state: 'active',
        revision_no: 4,
        head_revision: 'rev-abcdef123456',
        payload: { summary: '这是一段足够长的测试摘要内容，不需要额外草稿请求。' },
        validity: 'unknown',
        identity: { requested: 'old-id', resolved: 'new-id', redirected: true },
      });
    }
    if (text.includes('/evidence/')) return makeResponse([{ effect: 'refutes', evidence: [{ evidence_id: 'e1', connector: 'fs', external_id: 'x', locator: 'L1', excerpt: '相反证据', content_hash: 'h', observed_at: '' }] }]);
    if (text.includes('/knowledge/') && text.endsWith('/document')) {
      const err = new Error('Not Found');
      err.status = 404;
      throw err;
    }
    throw new Error(`未预期请求 ${url}`);
  };

  await detailMod.selectKnowledge('old-id');
  await new Promise((resolve) => setTimeout(resolve, 20));

  assert.equal(state.query, '详情期间查询不变');
  assert.equal(state.selectedId, 'old-id');
  assert.equal(document.getElementById('detail-state').textContent, presentMod.lifecycleLabel('active'));
  assert.ok(document.getElementById('detail-validity').textContent.includes('有效期未知'));
  assert.ok(document.getElementById('detail-recall-status').textContent.includes('休眠'));
  assert.equal(document.getElementById('detail-identity-note').classList.contains('hidden'), false);
  assert.ok(document.getElementById('detail-identity-note').textContent.includes('重定向'));
  assert.equal(document.getElementById('rank-explanation').querySelectorAll('.rank-row').length, 6);
  assert.ok(document.getElementById('evidence-list').textContent.includes('反驳'), 'refutes 映射中文事实文案');
  assert.ok(!document.getElementById('evidence-list').textContent.includes('已核验'));

  const sourceButton = document.getElementById('detail-read-source');
  assert.equal(sourceButton.classList.contains('hidden'), false, '404 时来源按钮不隐藏');
  assert.equal(sourceButton.disabled, true, '404 时来源按钮禁用');
  assert.equal(document.getElementById('detail-source-note').textContent, presentMod.sourceMissingReason(404));

  // 去掉 detail.ts 的 onclick 双绑定；main.ts 仅一处 click 监听调用 locateInDocument。
  const detailSource = readFileSync(join(webDir, 'src', 'detail.ts'), 'utf8');
  const mainSource = readFileSync(join(webDir, 'src', 'main.ts'), 'utf8');
  assert.equal(detailSource.includes('button.onclick'), false);
  const mainBindings = mainSource.match(/element\('detail-read-source'\)\.addEventListener\('click'/g) || [];
  assert.equal(mainBindings.length, 1);
});

test('detail uses card title over source breadcrumb and caches repeated source probes by knowledge id', async () => {
  const { state } = stateMod;
  const kid = 'kno_breadcrumb_title_cache_test';
  const row = item(kid, { title: '左卡一致标题' });
  state.items = [row];
  state.outcome = outcomeFor([row]);
  let sourceCalls = 0;
  fetchImpl = async (url) => {
    const text = String(url);
    if (text.includes('/canonical/')) {
      return makeResponse({
        knowledge_id: kid, kind: 'assertion', state: 'active', revision_no: 1, head_revision: 'rev_1',
        payload: { payload: 'assertion', value: { claim_text: '[a1b2c3.md > 来源标题]\n真实正文摘要内容，讨论前缀缓存稳定性。' } },
        validity: 'unknown',
      });
    }
    if (text.includes('/evidence/')) return makeResponse([]);
    if (text.includes('/knowledge/') && text.endsWith('/document')) {
      sourceCalls += 1;
      return makeResponse({ error: 'Not Found' }, false, 404);
    }
    return makeResponse({});
  };
  await detailMod.selectKnowledge(kid);
  await detailMod.selectKnowledge(kid);
  assert.equal(document.getElementById('detail-title').textContent, '左卡一致标题');
  assert.ok(!document.getElementById('detail-summary').textContent.includes('a1b2c3.md >'));
  assert.ok(document.getElementById('detail-summary').textContent.includes('真实正文摘要'));
  assert.equal(sourceCalls, 1, '同一知识重复选中应复用原文映射缓存，不反复打404接口');
});

test('reveal:false silent search updates results without opening left drawer, while user search reveals it', async () => {
  const { state } = stateMod;
  document.getElementById('workbench-left').classList.add('hidden');
  document.body.classList.remove('left-drawer-open');
  state.query = '静默预热';
  const row = item('kno_silent_reveal_test', { title: '静默预热的对象' });
  fetchImpl = async (url) => {
    if (String(url).includes('/scene/')) return makeResponse({ operation_id: 'op-silent', snapshot_id: 'snap-s', splat_count: 0, edge_count: 0, splats: [], edges: [] });
    return makeResponse(outcomeFor([row]));
  };
  await searchMod.runSearch(undefined, { reveal: false });
  assert.equal(state.items.length, 1, '静默检索仍写入结果数据');
  assert.equal(document.getElementById('workbench-left').classList.contains('hidden'), true, '静默检索不得弹开左浮窗');
  assert.equal(document.body.classList.contains('left-drawer-open'), false);

  await searchMod.runSearch();
  assert.equal(document.getElementById('workbench-left').classList.contains('hidden'), false, '用户主动检索仍弹出结果浮窗');
});

test('ops.ts initial health preload is silent and leaves search input placeholder clean', () => {
  const opsSource = readFileSync(join(webDir, 'src/ops.ts'), 'utf8');
  assert.ok(opsSource.includes("runSearch(undefined, { reveal: false })"), '首屏自动预热必须传 reveal:false');
  const preloadBlock = opsSource.slice(opsSource.indexOf('stats.knowledge > 0'), opsSource.indexOf('stats.knowledge > 0') + 260);
  assert.ok(!preloadBlock.includes("element<HTMLInputElement>('search-input').value"), '静默预热不应把默认词写进搜索框');
});

test('final scene-heading CSS override keeps it clear of the left rail', () => {
  const css = readFileSync(join(webDir, 'src/styles.css'), 'utf8');
  const tailRule = css.lastIndexOf('/* 场景标题牌避开左侧 rail');
  assert.ok(tailRule > css.indexOf('#universe .scene-heading'), '场景标题必须有末尾覆盖规则修正left:14px');
  const desktopTail = css.slice(tailRule);
  assert.ok(/left:\s*86px/.test(desktopTail), '桌面场景标题应在 rail(右边缘72px) 右侧');
  assert.ok(/left:\s*76px/.test(desktopTail), '小屏场景标题应避开左侧小屏 rail(right=63px)');
});

test('help drawer contains detailed beginner guide with real button labels and readable typography', () => {
  assert.ok(indexHtml.includes('使用指南 · 新手从零上手'));
  for (const label of ['0 完全没记住', '5 立刻想起', '载入合成示例', '发布提案', '解析 → 证据 → 索引 → 可检索', '作者与审核者需分离', '列表视图', 'owner.token', '不会物理删除']) {
    assert.ok(indexHtml.includes(label), `新手指南缺少真实界面说明：${label}`);
  }
  assert.ok(!indexHtml.includes('<details'), '指南不使用折叠 details 语法');
  const css = readFileSync(join(webDir, 'src/styles.css'), 'utf8');
  assert.ok(css.includes('#help-drawer .beginner-guide {') && css.includes('font-size: 13px; line-height: 1.75'), '指南正文字号需为可读的13px');
});

test('openDocument shows center document view without hiding left/right columns or changing query', async () => {
  const { state } = stateMod;
  state.query = '阅读时保留查询';
  const centerDoc = document.getElementById('center-document-view');
  const stage = document.getElementById('reader-stage');
  centerDoc.classList.add('hidden');
  stage.classList.add('hidden');
  document.getElementById('inspector-drawer').classList.remove('hidden');
  stateMod.showLeftPanel('search', document);
  fetchImpl = async (url) => {
    assert.ok(String(url).includes('/documents/doc-1'));
    return makeResponse({
      document_id: 'doc-1', source_path: '/data/doc-1.md', title: '测试文档', summary: '摘要', tags: ['tag'],
      section_count: 1, char_count: 100, quality: 'ok', updated_at: '',
      sections: [{ section_index: 0, heading: '第一节', level: 2, content: '正文段落内容', knowledge_id: null }],
    });
  };
  await documentsMod.openDocument('doc-1');
  assert.equal(centerDoc.classList.contains('hidden'), false);
  assert.equal(stage.classList.contains('hidden'), false);
  assert.equal(document.getElementById('inspector-drawer').classList.contains('hidden'), false);
  assert.equal(document.getElementById('left-tab-search').classList.contains('hidden'), false);
  assert.equal(state.query, '阅读时保留查询');
});

test('filteredScene keeps edges whose endpoints are visible when filtering by concept kind', () => {
  const { state } = stateMod;
  state.items = [item('c1'), item('c2'), item('t1', { kind: 'topic' })];
  state.scene.splats = ['c1', 'c2', 't1'].map((knowledge_id) => ({ knowledge_id }));
  const directEdge = {
    relation_id: 'rel-not-in-items',
    predicate: 'related',
    from_id: 'c1',
    to_id: 'c2',
    participants: [{ role: 'subject', knowledge_id: 'c1' }, { role: 'object', knowledge_id: 'c2' }],
  };
  const crossKindEdge = {
    relation_id: 'rel-cross-kind',
    predicate: 'related',
    from_id: 'c1',
    to_id: 't1',
    participants: [{ role: 'subject', knowledge_id: 'c1' }, { role: 'object', knowledge_id: 't1' }],
  };
  state.scene.edges = [directEdge, crossKindEdge];
  state.kind = 'concept';

  const scene = searchMod.filteredScene();
  assert.deepEqual(scene.splats.map((splat) => splat.knowledge_id), ['c1', 'c2']);
  assert.deepEqual(scene.edges.map((edge) => edge.relation_id), ['rel-not-in-items']);
});

test('filteredScene falls back to participants endpoints and supports all/relation modes', () => {
  const { state } = stateMod;
  state.items = [
    item('c1'),
    item('c2'),
    item('t1', { kind: 'topic' }),
    item('rel-participant', { kind: 'relation' }),
  ];
  state.scene.splats = ['c1', 'c2', 't1'].map((knowledge_id) => ({ knowledge_id }));
  const participantEdge = {
    relation_id: 'rel-participant',
    predicate: 'related',
    participants: [{ role: 'subject', knowledge_id: 'c1' }, { role: 'object', knowledge_id: 'c2' }],
  };
  const crossKindParticipantEdge = {
    relation_id: 'rel-participant-cross',
    predicate: 'related',
    participants: [{ role: 'subject', knowledge_id: 'c1' }, { role: 'object', knowledge_id: 't1' }],
  };
  state.scene.edges = [participantEdge, crossKindParticipantEdge];

  state.kind = 'concept';
  assert.deepEqual(
    searchMod.filteredScene().edges.map((edge) => edge.relation_id),
    ['rel-participant'],
    'from_id/to_id 缺省时 participant 两端均可见的关系边应保留',
  );

  state.kind = 'all';
  assert.equal(searchMod.filteredScene(), state.scene, 'kind=all 原样返回 scene');

  state.kind = 'relation';
  state.scene.edges = [
    participantEdge,
    { ...participantEdge, relation_id: 'rel-other', from_id: 'c1', to_id: 'c2' },
  ];
  assert.deepEqual(
    searchMod.filteredScene().edges.map((edge) => edge.relation_id),
    ['rel-participant'],
    'kind=relation 按可见关系项的 relation_id 匹配保留',
  );
});
