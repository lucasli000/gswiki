import { test, before, after } from 'node:test';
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
const indexHtml = readFileSync(join(webDir, 'index.html'), 'utf8');
const require = createRequire(import.meta.url);

const camelCase = (name) => name.replace(/-([a-z])/g, (_, c) => c.toUpperCase());

class FakeClassList {
  constructor(el) { this.el = el; }
  get set() { return new Set((this.el._className || '').split(/\s+/).filter(Boolean)); }
  save(set) { this.el._className = [...set].join(' '); }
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
  const attrMatch = /^\[([^\]=]+)(?:="([^"]*)")?\]$/.exec(selector);
  if (attrMatch) {
    const value = el.getAttribute(attrMatch[1]);
    return value !== null && (attrMatch[2] === undefined || String(value) === attrMatch[2]);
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
    this.hidden = false;
    this.type = '';
    this.onclick = null;
    this.onsubmit = null;
    this.open = false;
    this.classList = new FakeClassList(this);
  }
  get className() { return this._className; }
  set className(value) { this._className = String(value); }
  get id() { return this.attributes.id || ''; }
  set id(value) { this.attributes.id = String(value); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(''); }
  set textContent(value) { this._text = value == null ? '' : String(value); this.children = []; }
  get innerHTML() { return this._html || ''; }
  set innerHTML(value) { this._html = String(value); this._text = ''; this.children = []; }
  append(...nodes) {
    for (const raw of nodes) {
      const node = typeof raw === 'string' ? this.ownerDocument.createTextNode(raw) : raw;
      if (node.parentNode) node.parentNode.removeChild(node);
      node.parentNode = this;
      this.children.push(node);
    }
  }
  appendChild(node) { this.append(node); return node; }
  removeChild(node) {
    const index = this.children.indexOf(node);
    if (index >= 0) this.children.splice(index, 1);
    node.parentNode = null;
    return node;
  }
  replaceChildren(...nodes) { this.children = []; this._text = ''; this.append(...nodes); }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name === 'class') this.className = String(value);
    if (name.startsWith('data-')) this.dataset[camelCase(name.slice(5))] = String(value);
  }
  getAttribute(name) { return name in this.attributes ? this.attributes[name] : null; }
  removeAttribute(name) { delete this.attributes[name]; }
  addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
  removeEventListener(type, fn) { this.listeners[type] = (this.listeners[type] || []).filter((f) => f !== fn); }
  dispatchEvent(event) {
    if (!event.target) event.target = this;
    for (const fn of [...(this.listeners[event.type] || [])]) fn.call(this, event);
    return true;
  }
  click() {
    if (this.disabled) return;
    if (this.onclick) this.onclick({ type: 'click', target: this, preventDefault() {} });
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
    for (const child of this.children) {
      if (child.tagName !== '#text') { out.push(child); child._descendants(out); }
    }
    return out;
  }
  querySelectorAll(selector) {
    const parts = selector.trim().split(/\s+/);
    return this._descendants().filter((el) => {
      if (!matchesSimple(el, parts[parts.length - 1])) return false;
      let ancestor = el.parentNode;
      for (let i = parts.length - 2; i >= 0; i -= 1) {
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
    this.listeners = {};
    this.documentElement = new FakeElement('html', this);
    this.body = new FakeElement('body', this);
    this.documentElement.append(this.body);
    this.activeElement = this.body;
    this.visibilityState = 'visible';
    if (html) this.parse(html);
  }
  createElement(tag) { return new FakeElement(tag, this); }
  createTextNode(text) { const node = new FakeElement('#text', this); node._text = text; return node; }
  getElementById(id) { return this.byId.get(id) || null; }
  querySelectorAll(selector) { return this.body.querySelectorAll(selector); }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
  removeEventListener(type, fn) { this.listeners[type] = (this.listeners[type] || []).filter((f) => f !== fn); }
  dispatchEvent(event) {
    if (!event.target) event.target = this;
    for (const fn of [...(this.listeners[event.type] || [])]) fn.call(this, event);
    return true;
  }
  parse(html) {
    const voidTags = new Set(['meta', 'link', 'input', 'br', 'hr', 'img']);
    const stack = [this.body];
    const tagRe = /(<\/?[a-zA-Z][\w-]*(?:\s+[a-zA-Z_:][\w:.-]*(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*\s*\/?>)|([^<]+)/g;
    let match;
    while ((match = tagRe.exec(html))) {
      if (match[2]) continue;
      const raw = match[1];
      if (raw.startsWith('</')) { stack.pop(); continue; }
      const tagMatch = /^<([a-zA-Z][\w-]*)/.exec(raw);
      if (!tagMatch) continue;
      const tag = tagMatch[1].toLowerCase();
      if (tag === 'script' || tag === 'style') {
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
        const val = am[3] ?? am[4] ?? am[5] ?? '';
        el.setAttribute(am[1], val);
        if (am[1] === 'value') el.value = val;
      }
      if (el.id) this.byId.set(el.id, el);
      stack[stack.length - 1].append(el);
      if (!voidTags.has(tag) && !raw.endsWith('/>')) stack.push(el);
    }
  }
}

function minimalDocument(ids, classes = {}) {
  const doc = new FakeDocument('');
  for (const id of ids) {
    const el = new FakeElement(id.includes('button') ? 'button' : 'div', doc);
    el.id = id;
    el.className = classes[id] || '';
    if (classes[id]) el.classList.add(...classes[id].split(/\s+/).filter(Boolean));
    doc.byId.set(id, el);
    doc.body.append(el);
  }
  return doc;
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

const tick = (ms = 10) => new Promise((resolve) => setTimeout(resolve, ms));
const response = (body, ok = true, status = 200) => ({ ok, status, json: async () => body, text: async () => JSON.stringify(body) });

const item = (id) => ({
  knowledge_id: id, revision_id: `rev-${id}`, kind: 'concept', title: `标题 ${id}`, summary: `摘要 ${id}`,
  grounding: 'single_source', recall_status: 'active', direct_relevance: 0.7, match_routes: ['lexical'],
});
const outcomeFor = (id, items = [item(`${id}-item`)]) => ({
  operation_id: id, decision_id: `dec-${id}`, snapshot_id: `snap-${id}`,
  slice: { items, next_cursor: null, coverage: { returned: items.length, omitted: 0, complete: true } },
  trace: { stages: [] }, audit_status: 'ok', cache: 'miss',
});
const emptyScene = () => ({
  operation_id: '', snapshot_id: '', splat_count: 0, edge_count: 0,
  projection: 'deterministic_search_slice_v2', splats: [], edges: [],
});
const docDetail = (id, title) => ({
  document_id: id, title, summary: `${title}摘要`, source_path: `/tmp/${id}.md`,
  section_count: 1, char_count: 20, quality: 'ok', tags: [],
  sections: [{ heading: `${title}章节`, level: 2, content: `${title}正文`, char_count: 20, ordinal: 0 }],
});

let mainDoc;
let mainWindow;
let importPanel;
let governance;
let review;
let documents;
let searchMod;
let stateMod;
let workbenchFeatures;
let defaultFetch;

before(async () => {
  const outDir = mkdtempSync(join(tmpdir(), 'gswiki-review-bugs-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  try {
    execFileSync(tscBin, [
      'src/main.ts', 'src/import-panel.ts', 'src/governance-panel.ts', 'src/review-panel.ts',
      'src/documents.ts', 'src/search.ts',
      '--target', 'ES2022', '--module', 'commonjs', '--moduleResolution', 'node',
      '--lib', 'ES2022,DOM', '--esModuleInterop', '--skipLibCheck', '--rootDir', 'src', '--outDir', outDir,
    ], { cwd: webDir, stdio: 'pipe' });
  } catch (err) {
    const diagnostics = String(err.stdout?.toString() || '');
    const lines = diagnostics.split('\n').filter((line) => /error TS/.test(line));
    const onlyThreeAddon = lines.length > 0 && lines.every((line) => line.includes('TS2307') && line.includes('three/addons/'));
    if (!onlyThreeAddon || !existsSync(join(outDir, 'main.js'))) {
      throw new Error(`编译失败: ${diagnostics || err.message}`);
    }
  }

  mainDoc = new FakeDocument(indexHtml);
  const windowListeners = {};
  mainWindow = {
    location: { search: '?no-webgl=1', pathname: '/', hash: '' },
    history: { replaceState() {} },
    setTimeout, clearTimeout, setInterval, clearInterval,
    matchMedia: () => ({ matches: false }),
    addEventListener(type, fn) { (windowListeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { windowListeners[type] = (windowListeners[type] || []).filter((f) => f !== fn); },
    dispatchEvent(event) { for (const fn of [...(windowListeners[event.type] || [])]) fn(event); return true; },
  };
  globalThis.window = mainWindow;
  globalThis.document = mainDoc;
  globalThis.CustomEvent = class CustomEvent {
    constructor(type, init = {}) { this.type = type; this.detail = init.detail; }
  };
  globalThis.fetch = defaultFetch = async (url, init = {}) => {
    const path = String(url);
    if (path.endsWith('/session')) return response({ authenticated: false, actor: 'tester' });
    if (path.includes('/search/') && path.endsWith('/exposed')) return response({});
    if (path.endsWith('/search')) {
      const body = JSON.parse(init.body || '{}');
      return response(outcomeFor(`op-default-${body.query || 'q'}`));
    }
    if (path.includes('/scene/')) return response(emptyScene());
    if (path.includes('/memory/due')) return response({ items: [] });
    return response({ items: [] });
  };

  importPanel = require(join(outDir, 'import-panel.js'));
  governance = require(join(outDir, 'governance-panel.js'));
  review = require(join(outDir, 'review-panel.js'));
  documents = require(join(outDir, 'documents.js'));
  searchMod = require(join(outDir, 'search.js'));
  stateMod = require(join(outDir, 'state.js'));
  workbenchFeatures = require(join(outDir, 'workbench-features.js'));
  require(join(outDir, 'main.js'));
  await tick(30);
});

after(() => {
  workbenchFeatures?.stopWorkbenchFeatures();
  mainWindow?.dispatchEvent({ type: 'beforeunload' });
});

test('#14 Esc and backdrop dismissal cancel import polling and prevent completion side effects', async () => {
  const dialog = mainDoc.getElementById('import-dialog');
  const input = mainDoc.getElementById('search-input');
  const selectedEvents = [];
  const onSelected = (event) => selectedEvents.push(event.detail);
  mainWindow.addEventListener('gswiki:select-knowledge', onSelected);

  for (const trigger of ['escape', 'backdrop']) {
    importPanel.mountImportPanel({
      document: mainDoc,
      api: async () => ({ items: [] }),
      postJson: async () => ({}),
    });
    dialog.classList.remove('hidden');
    dialog.hidden = false;
    input.value = '保持原查询';
    let pollCalls = 0;
    const firstGet = deferred();
    let sleepCalls = 0;
    importPanel.mountImportPanel({
      document: mainDoc,
      intervalMs: 5,
      successCloseDelayMs: 0,
      sleep: async () => { sleepCalls += 1; },
      postJson: async () => ({ job_id: `job-${trigger}` }),
      api: async (path) => {
        if (!path.startsWith('/jobs/job-')) return { items: [] };
        pollCalls += 1;
        if (pollCalls === 1) return firstGet.promise;
        return { job_id: 'job-late', state: 'succeeded', progress: 'done', result: { first_knowledge_id: 'k-late', query_hint: '不应写入' } };
      },
    });
    mainDoc.getElementById('import-text').value = '导入正文足够长';
    mainDoc.getElementById('import-form').onsubmit({ preventDefault() {} });
    await tick();
    assert.equal(pollCalls, 1);

    if (trigger === 'escape') {
      mainDoc.dispatchEvent({ type: 'keydown', key: 'Escape', preventDefault() {} });
    } else {
      dialog.dispatchEvent({ type: 'click', target: dialog, preventDefault() {} });
    }
    assert.equal(dialog.classList.contains('hidden'), true, `${trigger} hides import dialog`);
    assert.equal(dialog.hidden, true, `${trigger} sets dialog.hidden`);

    if (trigger === 'escape') {
      firstGet.resolve({
        job_id: `job-${trigger}`, state: 'succeeded', progress: 'done',
        result: { first_knowledge_id: 'k-esc-late', query_hint: 'Esc后不应检索' },
      });
    } else {
      firstGet.resolve({ job_id: `job-${trigger}`, state: 'running', progress: '{"stage":"parse","completed":1,"total":4}' });
    }
    await tick(30);
    assert.equal(pollCalls, 1, `${trigger} stops subsequent polling after deferred GET`);
    assert.equal(sleepCalls, 0, `${trigger} does not schedule another poll sleep`);
    assert.equal(input.value, '保持原查询');
    assert.equal(selectedEvents.length, 0, `${trigger} does not emit select-knowledge`);
  }
  mainWindow.removeEventListener('gswiki:select-knowledge', onSelected);
});

test('#15 summary proposal uses tagged canonical body for object title and current summary baseline', async () => {
  const doc = minimalDocument(
    ['workbench-proposal-list', 'governance-detail-panel', 'changeset-panel', 'tab-overview', 'tab-evidence'],
    { 'governance-detail-panel': 'hidden', 'changeset-panel': 'hidden' },
  );
  const proposal = {
    proposal_id: 'p-summary-1', kind: 'summary', status: 'proposed', dataset_split: 'frozen',
    validation_errors: [],
    payload: { knowledge_id: 'k-obj', summary: '当前已有摘要\n拟议新增内容' },
  };
  const deps = {
    document: doc, state: {}, currentActor: 'reviewer-1',
    postJson: async () => ({}),
    api: async (path) => {
      if (path.startsWith('/workshop/proposals')) return { items: [proposal] };
      if (path === '/canonical/k-obj') {
        return {
          knowledge_id: 'k-obj', kind: 'concept',
          payload: { payload: 'concept', value: { name: '对象名', summary: '当前已有摘要' } },
        };
      }
      if (path.startsWith('/evidence/')) return { entries: [] };
      throw new Error(`unexpected api ${path}`);
    },
  };
  await governance.refreshGovernancePanel(deps);
  await governance.openGovernanceProposal('p-summary-1', deps);

  const panel = doc.getElementById('governance-detail-panel');
  const endpointTitle = panel.querySelector('.governance-endpoint strong')?.textContent;
  assert.ok(endpointTitle?.startsWith('对象名（k-obj）'), `标题应使用 payload.value.name，实际 ${endpointTitle}`);
  assert.equal(panel.querySelector('.current-summary')?.textContent, '当前已有摘要');
  const diffText = panel.querySelector('.proposal-diff')?.textContent || '';
  assert.ok(diffText.includes('当前已有摘要'), 'diff 保留已有摘要基线');
  assert.ok(!diffText.includes('（当前摘要为空）'), '不得把非空当前摘要显示为空');
  assert.ok(!panel.querySelectorAll('.diff-removed').some((row) => row.textContent.includes('当前已有摘要')));
});

test('#16 outcome exposure keeps its originating scope and scope-select change re-searches in new scope', async () => {
  const { state } = stateMod;
  const scopeA = { scope_type: 'harness', scope_id: 'scope-a' };
  const scopeB = { scope_type: 'global', scope_id: '' };
  state.outcome = outcomeFor('op-scope-a', [item('k-a')]);
  state.items = state.outcome.slice.items;
  state.outcomeScope = scopeA;
  state.memoryScope = scopeB;
  state.kind = 'all';
  state.query = '';
  const renderedScopes = [];
  const capture = (event) => renderedScopes.push(event.detail.memoryScope);
  mainWindow.addEventListener('gswiki:search-rendered', capture);
  searchMod.renderResults();
  assert.deepEqual(renderedScopes.at(-1), scopeA, 'manual render after scope switch attributes operation to scope A');

  state.query = '范围切换后重搜';
  state.requestSequence = 10;
  const searchBodies = [];
  globalThis.fetch = async (url, init = {}) => {
    const path = String(url);
    if (path.endsWith('/search')) {
      const body = JSON.parse(init.body || '{}');
      searchBodies.push(body);
      return response(outcomeFor('op-scope-b'));
    }
    if (path.includes('/scene/')) return response(emptyScene());
    return defaultFetch(url, init);
  };
  try {
    const scopeSelect = mainDoc.getElementById('scope-select');
    scopeSelect.value = 'global';
    scopeSelect.dispatchEvent({ type: 'change', target: scopeSelect, preventDefault() {} });
    assert.ok(state.requestSequence > 10, 'scope change invalidates in-flight search sequence');
    await tick(30);
    assert.ok(searchBodies.some((body) => body.query === state.query && body.memory_scope?.scope_type === 'global' && body.memory_scope?.scope_id === ''),
      `非空 query 切 scope 应以 B scope 重搜，实际 ${JSON.stringify(searchBodies)}`);
    assert.deepEqual(state.outcomeScope, scopeB, 'successful B search records B as outcomeScope');
  } finally {
    globalThis.fetch = defaultFetch;
    mainWindow.removeEventListener('gswiki:search-rendered', capture);
  }
});

test('#17 slow refreshDuePanel response for old scope cannot overwrite newer scope items', async () => {
  const doc = minimalDocument(['review-list', 'review-empty', 'review-scope-note', 'refresh-due-button']);
  const scopeA = { scope_type: 'harness', scope_id: 'due-a' };
  const scopeB = { scope_type: 'harness', scope_id: 'due-b' };
  const sharedState = { memoryScope: scopeA };
  const deferredByScope = { A: deferred(), B: deferred() };
  const deps = {
    document: doc, state: sharedState, postJson: async () => ({}),
    api: async (path) => {
      if (path.includes('scope_id=due-a')) return deferredByScope.A.promise;
      if (path.includes('scope_id=due-b')) return deferredByScope.B.promise;
      throw new Error(`unexpected due path ${path}`);
    },
  };
  const dueItem = (id) => ({ knowledge_id: id, title: `到期-${id}`, summary: `摘要-${id}` });
  const pendingA = review.refreshDuePanel(deps);
  sharedState.memoryScope = scopeB;
  const pendingB = review.refreshDuePanel(deps);
  deferredByScope.B.resolve({ items: [dueItem('item-B')] });
  await pendingB;
  assert.equal(doc.getElementById('review-list').querySelector('.review-card')?.dataset.knowledgeId, 'item-B');
  assert.equal(doc.getElementById('review-list').querySelector('.review-expand-button')?.disabled, false);

  deferredByScope.A.resolve({ items: [dueItem('item-A')] });
  await pendingA;
  const cards = doc.getElementById('review-list').querySelectorAll('.review-card');
  assert.deepEqual(cards.map((card) => card.dataset.knowledgeId), ['item-B'], 'late A response must not replace B list');
});

test('#18 locateInDocument cannot overwrite a document opened while its mapping request is pending', async () => {
  const { state } = stateMod;
  const mapping = deferred();
  globalThis.fetch = async (url) => {
    const path = String(url);
    if (path.includes('/knowledge/k-late/document')) return mapping.promise.then((body) => response(body));
    if (path.endsWith('/documents/docA')) return response(docDetail('docA', '文档A'));
    if (path.endsWith('/documents/docB')) return response(docDetail('docB', '文档B'));
    throw new Error(`unexpected document fetch ${url}`);
  };
  try {
    state.activeDocument = null;
    const locatePromise = documents.locateInDocument('k-late');
    await documents.openDocument('docB');
    assert.equal(mainDoc.getElementById('reader-doc-title').textContent, '文档B');
    mapping.resolve({ document_id: 'docA', section_index: 0 });
    await locatePromise;
    assert.equal(mainDoc.getElementById('reader-doc-title').textContent, '文档B', 'late locate must not open docA over docB');
    assert.equal(state.activeDocument?.document_id, 'docB');
  } finally {
    globalThis.fetch = defaultFetch;
  }
});
