import { test, before, beforeEach, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const here = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(here, '..');
const tscBin = join(webDir, 'node_modules', '.bin', 'tsc');
const require = createRequire(import.meta.url);

let review;
let detailMod;
let searchMod;
let stateMod;
let presentMod;

class FakeClassList {
  constructor(el) { this.el = el; }
  get set() { return new Set(String(this.el._className || '').split(/\s+/).filter(Boolean)); }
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

function matchesSelector(el, selector) {
  if (!el || !el.tagName || el.tagName === '#text') return false;
  selector = selector.trim();
  const attrMatch = /^\[([^\]=]+)(?:="([^"]*)")?\]$/.exec(selector);
  if (attrMatch) {
    const val = el.getAttribute(attrMatch[1]);
    return val !== null && (attrMatch[2] === undefined || String(val) === attrMatch[2]);
  }
  if (selector.startsWith('.')) return selector.slice(1).split('.').every((p) => el.classList.contains(p));
  if (selector.includes('.')) {
    const [tag, ...classes] = selector.split('.');
    return (!tag || el.tagName.toLowerCase() === tag.toLowerCase()) && classes.every((c) => el.classList.contains(c));
  }
  return el.tagName.toLowerCase() === selector.toLowerCase();
}

class FakeElement {
  constructor(tagName, doc) {
    this.tagName = tagName.toUpperCase();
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
    this.classList = new FakeClassList(this);
  }
  get className() { return this._className; }
  set className(value) { this._className = String(value); }
  get id() { return this.attributes.id || ''; }
  set id(value) { this.attributes.id = String(value); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(''); }
  set textContent(value) {
    this._text = value === undefined || value === null ? '' : String(value);
    this.children = [];
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node.parentNode) node.parentNode.removeChild(node);
      node.parentNode = this;
      this.children.push(node);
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
    this.children = [];
    this._text = '';
    this.append(...nodes);
  }
  setAttribute(name, value) { this.attributes[name] = String(value); }
  getAttribute(name) { return name in this.attributes ? this.attributes[name] : null; }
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
    if (this.onclick) this.onclick({ target: this, preventDefault() {} });
    this.dispatchEvent({ type: 'click', target: this, preventDefault() {} });
  }
  focus() { this.ownerDocument.activeElement = this; }
  closest(selector) {
    let cur = this;
    while (cur) {
      if (matchesSelector(cur, selector)) return cur;
      cur = cur.parentNode;
    }
    return null;
  }
  querySelectorAll(selector) {
    const out = [];
    const visit = (node) => {
      for (const child of node.children) {
        if (matchesSelector(child, selector)) out.push(child);
        visit(child);
      }
    };
    visit(this);
    return out;
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] ?? null; }
}

const ALL_IDS = [
  'rank-explanation', 'summary-draft', 'summary-provenance', 'summary-draft-text',
  'inspector-drawer', 'results-drawer', 'audit-drawer', 'help-drawer', 'workshop-drawer', 'settings-drawer',
  'detail-title', 'detail-id', 'detail-summary', 'detail-kind', 'detail-state', 'detail-revision',
  'detail-snapshot', 'detail-validity', 'detail-recall-status', 'detail-identity-note', 'detail-relations',
  'evidence-list', 'evidence-count', 'detail-read-source', 'detail-source-note', 'tab-overview', 'tab-evidence',
  'search-retry-button', 'result-count', 'results', 'universe-list', 'load-more', 'search-input',
  'import-open-button', 'loading', 'search-submit', 'search-status', 'search-error-note', 'scene-heading',
  'scene-legend', 'scene-query', 'scene-subtitle', 'welcome', 'suggestions', 'search-summary', 'summary-nodes',
  'summary-edges', 'relation-legend', 'summary-snapshot', 'toast', 'scope-select', 'search-form',
  'governance-detail-panel', 'changeset-panel', 'memory-action-status', 'detail-recall-status',
  'feedback-helpful', 'feedback-unhelpful', 'feedback-applied', 'feedback-correct',
  'recall-retire', 'recall-dormant', 'recall-resume', 'recall-restore',
  'review-list', 'review-empty', 'review-scope-note', 'refresh-due-button',
  'left-tab-search', 'left-tab-review', 'left-tab-governance', 'left-tab-jobs', 'left-tab-harness', 'workbench-left',
];

function makeFakeDocument(ids = ALL_IDS, initialClasses = {}) {
  const doc = {
    nodes: new Map(),
    body: null,
    documentElement: null,
    activeElement: null,
    createElement(tag) { return new FakeElement(tag, doc); },
    createTextNode(text) { const n = new FakeElement('#text', doc); n.textContent = text; return n; },
    getElementById(id) { return doc.nodes.get(id) ?? null; },
    querySelectorAll(selector) {
      const out = [];
      for (const node of doc.nodes.values()) {
        if (matchesSelector(node, selector)) out.push(node);
        for (const child of node.querySelectorAll(selector)) out.push(child);
      }
      return out;
    },
    querySelector(selector) { return doc.querySelectorAll(selector)[0] ?? null; },
  };
  for (const id of ids) {
    const el = new FakeElement(id.includes('button') || id.startsWith('feedback') || id.startsWith('recall') ? 'button' : 'div', doc);
    el.id = id;
    if (initialClasses[id]) el.className = initialClasses[id];
    doc.nodes.set(id, el);
  }
  doc.body = new FakeElement('body', doc);
  doc.documentElement = new FakeElement('html', doc);
  doc.activeElement = doc.body;
  return doc;
}

function makeFakeWindow() {
  const listeners = {};
  return {
    listeners,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    location: { search: '' },
    matchMedia: () => ({ matches: false }),
    addEventListener(type, fn) { (listeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { listeners[type] = (listeners[type] || []).filter((f) => f !== fn); },
    dispatchEvent(event) {
      for (const fn of [...(listeners[event.type] || [])]) fn(event);
      return true;
    },
  };
}

function makeResponse(body, ok = true, status = 200) {
  return { ok, status, json: async () => body };
}

const tick = (ms = 20) => new Promise((resolve) => setTimeout(resolve, ms));

const baseDetail = (overrides) => ({
  knowledge_id: 'k1',
  kind: 'concept',
  state: 'active',
  revision_no: 2,
  head_revision: 'rev-1234567890',
  payload: { summary: '普通摘要文本足够长' },
  ...overrides,
});

before(() => {
  const outDir = mkdtempSync(join(tmpdir(), 'gswiki-review-detail-fixes-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  try {
    execFileSync(
      tscBin,
      [
        'src/review-panel.ts',
        'src/detail.ts',
        'src/search.ts',
        'src/payload.ts',
        'src/present.ts',
        'src/types.ts',
        '--target', 'ES2022',
        '--module', 'commonjs',
        '--moduleResolution', 'node',
        '--lib', 'ES2022,DOM',
        '--esModuleInterop',
        '--skipLibCheck',
        '--rootDir', 'src',
        '--outDir', outDir,
      ],
      { cwd: webDir, stdio: 'pipe' },
    );
  } catch (err) {
    const diagnostics = String(err.stdout?.toString() || '');
    const lines = diagnostics.split('\n').filter((line) => /error TS/.test(line));
    const onlyThreeAddon = lines.length > 0 && lines.every((line) => line.includes('TS2307') && line.includes('three/addons/'));
    if (!onlyThreeAddon || !existsSync(join(outDir, 'detail.js'))) {
      throw new Error(`编译失败: ${diagnostics || err.message}`);
    }
  }
  review = require(join(outDir, 'review-panel.js'));
  detailMod = require(join(outDir, 'detail.js'));
  searchMod = require(join(outDir, 'search.js'));
  stateMod = require(join(outDir, 'state.js'));
  presentMod = require(join(outDir, 'present.js'));
});

let originalWindow;
let originalDocument;
let originalFetch;

beforeEach(() => {
  originalWindow = globalThis.window;
  originalDocument = globalThis.document;
  originalFetch = globalThis.fetch;
  globalThis.CustomEvent = class CustomEvent {
    constructor(type, init = {}) { this.type = type; this.detail = init.detail; }
  };
  globalThis.window = makeFakeWindow();
  globalThis.document = makeFakeDocument();
  Object.assign(stateMod.state, {
    query: '', items: [], outcome: null, operations: [], kind: 'all',
    selectedId: null, detail: null, evidence: [], requestSequence: 0,
    selectionSequence: 0, memoryScope: null, leftTab: 'search',
  });
});

afterEach(() => {
  if (originalWindow === undefined) delete globalThis.window; else globalThis.window = originalWindow;
  if (originalDocument === undefined) delete globalThis.document; else globalThis.document = originalDocument;
  if (originalFetch === undefined) delete globalThis.fetch; else globalThis.fetch = originalFetch;
});

test('C1: detail unwraps tagged concept/assertion/relation payloads, passes scope, prefers response recall_status and probes source once', async () => {
  const urls = [];
  let docProbes = 0;
  const responses = {
    'k-concept': baseDetail({
      knowledge_id: 'k-concept',
      payload: { payload: 'concept', value: { name: '真名', summary: '真摘要：概念正文足够长', evidence_count: 2 } },
      recall_status: 'dormant',
    }),
    'k-assert': baseDetail({
      knowledge_id: 'k-assert',
      kind: 'assertion',
      payload: { payload: 'assertion', value: { claim_text: '真断言第一行\n补充说明' } },
      recall_status: null,
    }),
    'k-rel': baseDetail({
      knowledge_id: 'k-rel',
      kind: 'relation',
      payload: {
        payload: 'relation',
        value: {
          relation: {
            predicate_id: 'depends_on',
            participants: [
              { role_id: 'subject', target: { id: 'k-sub' } },
              { role_id: 'object', target: { value: '目标节点B' } },
            ],
          },
        },
      },
      recall_status: null,
    }),
  };
  globalThis.fetch = async (url) => {
    const text = String(url);
    urls.push(text);
    if (text.includes('/canonical/')) {
      const id = text.split('/canonical/')[1].split('?')[0];
      return makeResponse(responses[id]);
    }
    if (text.includes('/evidence/')) return makeResponse([]);
    if (text.includes('/knowledge/') && text.endsWith('/document')) {
      docProbes += 1;
      return makeResponse({ error: 'not found' }, false, 404);
    }
    throw new Error(`unexpected fetch ${text}`);
  };
  const { state } = stateMod;
  state.items = [{ knowledge_id: 'k-concept', title: '旧名', summary: '', recall_status: 'active' }];
  state.memoryScope = { scope_type: 'harness', scope_id: 'dsh win' };

  const gov = document.getElementById('governance-detail-panel');
  const cs = document.getElementById('changeset-panel');
  gov.classList.remove('hidden');
  cs.classList.remove('hidden');

  await detailMod.selectKnowledge('k-concept');
  await tick();
  assert.equal(document.getElementById('detail-title').textContent, '真名');
  assert.ok(document.getElementById('detail-summary').textContent.includes('真摘要'));
  assert.ok(urls.some((u) => u.includes('/canonical/k-concept?scope_type=harness&scope_id=dsh%20win')), `canonical URL 应带编码 scope: ${urls.join(', ')}`);
  assert.ok(document.getElementById('detail-recall-status').textContent.includes('休眠'), '本次响应 recall_status=dormant 优先于列表 active');
  assert.equal(gov.classList.contains('hidden'), true, '切换知识后旧提案面板 hidden');
  assert.equal(cs.classList.contains('hidden'), true, '切换知识后旧 changeset 面板 hidden');
  assert.equal(docProbes, 1, '每次选中只探测一次来源映射');

  await detailMod.selectKnowledge('k-assert');
  await tick();
  assert.ok(document.getElementById('detail-title').textContent.includes('真断言第一行'), `断言标题应来自 claim_text，实际: ${document.getElementById('detail-title').textContent}`);
  assert.ok(document.getElementById('detail-summary').textContent.includes('真断言第一行'), '断言摘要回退到 claim_text');
  assert.equal(docProbes, 2);

  await detailMod.selectKnowledge('k-rel');
  await tick();
  assert.equal(document.getElementById('detail-title').textContent, 'depends_on');
  const relText = document.getElementById('detail-relations').textContent;
  assert.ok(relText.includes('k-sub') && relText.includes('目标节点B'), `关系参与者应渲染，实际: ${relText}`);
  assert.equal(docProbes, 3);
});

test('C1: global scope keeps empty scope_id query key and review/title helpers unwrap tagged payload', async () => {
  const urls = [];
  globalThis.fetch = async (url) => {
    const text = String(url);
    urls.push(text);
    if (text.includes('/canonical/')) {
      return makeResponse(baseDetail({ payload: { payload: 'concept', value: { summary: '全局范围内足够长的摘要正文' } } }));
    }
    if (text.includes('/evidence/')) return makeResponse([]);
    if (text.includes('/document')) return makeResponse({ document_id: 'd1', section_index: 0 });
    throw new Error(`unexpected ${text}`);
  };
  stateMod.state.memoryScope = { scope_type: 'global', scope_id: '' };
  await detailMod.selectKnowledge('k-global');
  assert.ok(urls.some((u) => u.includes('/canonical/k-global?scope_type=global&scope_id=')), `global scope_id 保留: ${urls}`);

  assert.equal(
    review.canonicalSummaryText({ payload: { payload: 'concept', value: { summary: '复习真摘要' } } }),
    '复习真摘要',
  );
  const session = new review.ReviewSession([{ knowledge_id: 'k-a', title: 'A' }]);
  const expanded = await session.expand('k-a', async () => ({
    payload: { payload: 'assertion', value: { claim_text: '复习展开的真断言正文' } },
  }));
  assert.equal(expanded, '复习展开的真断言正文');

  const doc = makeFakeDocument();
  const posts = [];
  review.bindDetailMemoryActions({
    document: doc,
    state: {
      selectedId: 'k-t',
      detail: { knowledge_id: 'k-t', payload: { payload: 'concept', value: { name: 'Tagged标题' } } },
      memoryScope: null,
    },
    api: async () => ({}),
    postJson: async (path, body) => { posts.push({ path, body }); return { ok: true }; },
  });
  await doc.getElementById('feedback-helpful').onclick();
  assert.ok(posts[0].body.payload.content.includes('Tagged标题'), `反馈标题helper解包: ${posts[0].body.payload.content}`);
});

test('ReviewSession idempotency: same scope+quality retry reuses event_id and occurredAt, changed scope/quality gets fresh key, success clears', async () => {
  const session = new review.ReviewSession([{ knowledge_id: 'k1', title: 'K1' }]);
  const scopeA = { scope_type: 'harness', scope_id: 'dsh' };
  const bodies = [];
  let fail = true;
  const send = async (body) => {
    bodies.push(body);
    if (fail) throw new Error('offline');
    return { due_at: '2027-03-01T00:00:00Z' };
  };

  await assert.rejects(session.submitReview('k1', 3, send, { memoryScope: scopeA }), /offline/);
  await assert.rejects(
    session.submitReview('k1', 3, send, { memoryScope: scopeA, occurredAt: '2099-01-01T00:00:00.000Z' }),
    /offline/,
  );
  assert.equal(bodies[0].event_id, bodies[1].event_id, '同key失败重试复用 event_id');
  assert.equal(bodies[0].occurred_at, bodies[1].occurred_at, '同key失败重试复用 occurred_at');

  fail = false;
  await session.submitReview('k1', 4, send, { memoryScope: scopeA });
  assert.notEqual(bodies[2].event_id, bodies[0].event_id, '改 quality 后必须新 event_id，绝不把新 payload 绑旧 ID');

  const session2 = new review.ReviewSession([{ knowledge_id: 'k1', title: 'K1' }]);
  fail = true;
  await assert.rejects(session2.submitReview('k1', 3, send, { memoryScope: scopeA }), /offline/);
  await assert.rejects(session2.submitReview('k1', 3, send, { memoryScope: { scope_type: 'harness', scope_id: 'other' } }), /offline/);
  assert.notEqual(bodies[4].event_id, bodies[3].event_id, '改 scope 后必须新 event_id');
});

test('I2: scope-changed event refreshes /memory/due once for repeated mounts, updates scope note and disables rating while loading', async () => {
  const doc = makeFakeDocument();
  const requested = [];
  const scopeA = { scope_type: 'harness', scope_id: 'dsh' };
  const scopeB = { scope_type: 'project', scope_id: 'proj 2' };
  let releaseScopeB;
  const scopeBGate = new Promise((resolve) => { releaseScopeB = resolve; });
  const deps = {
    document: doc,
    state: { memoryScope: scopeA },
    api: async (path) => {
      if (path.startsWith('/memory/due')) {
        requested.push(path);
        if (path.includes('project')) {
          await scopeBGate;
          return [{ knowledge_id: 'k-b', title: 'B范围条目' }];
        }
        return [{ knowledge_id: 'k-a', title: 'A范围条目' }];
      }
      if (path.startsWith('/canonical/')) {
        return { payload: { payload: 'concept', value: { summary: '展开正文' } } };
      }
      throw new Error(`unexpected api ${path}`);
    },
    postJson: async () => ({}),
  };

  review.mountReviewPanel(deps);
  review.mountReviewPanel(deps);
  assert.equal((window.listeners['gswiki:scope-changed'] || []).length, 1, '重复 mount 不叠加 scope-changed listener');

  await review.refreshDuePanel(deps);
  doc.getElementById('review-list').querySelector('.review-expand-button').onclick();
  await tick();
  assert.ok(doc.getElementById('review-list').querySelectorAll('.review-quality').length === 6);

  deps.state.memoryScope = scopeB;
  window.dispatchEvent(new CustomEvent('gswiki:scope-changed'));
  await tick(5);
  const scopedCalls = requested.filter((p) => p.includes('scope_type=project'));
  assert.equal(scopedCalls.length, 1, `一次事件只发一次新 scope 请求: ${requested.join(', ')}`);
  assert.ok(scopedCalls[0].includes('scope_id=proj') && !scopedCalls[0].includes('dsh'), '请求使用新 scope_id');
  assert.ok(doc.getElementById('review-scope-note').textContent.includes('project') || doc.getElementById('review-scope-note').textContent.includes('proj'), `scope note 立即更新: ${doc.getElementById('review-scope-note').textContent}`);
  assert.ok(doc.getElementById('review-list').querySelectorAll('.review-quality').every((b) => b.disabled), '加载期间评分按钮临时禁用');

  releaseScopeB();
  await tick();
  assert.ok(doc.getElementById('review-list').textContent.includes('B范围条目'));
});

test('I3: sendRecallAction updates badge from response (top-level and nested) and state.items immediately', async () => {
  for (const [payloadResponse, expected] of [
    [{ recall_status: 'dormant' }, 'dormant'],
    [{ result: { recall_status: 'retired' } }, 'retired'],
    [{ state: { recall_status: 'active' } }, 'active'],
  ]) {
    const doc = makeFakeDocument();
    const items = [{ knowledge_id: 'k-r', recall_status: 'cooling' }];
    const refreshed = [];
    review.bindDetailMemoryActions({
      document: doc,
      confirm: () => true,
      state: { selectedId: 'k-r', detail: { knowledge_id: 'k-r', payload: { name: '召回项' } }, items, memoryScope: null },
      api: async () => ({}),
      postJson: async () => payloadResponse,
      selectKnowledge: (id) => refreshed.push(id),
    });
    await doc.getElementById('recall-dormant').onclick();
    assert.equal(doc.getElementById('detail-recall-status').textContent, `召回：${presentMod.recallStatusLabel(expected)}`);
    assert.equal(items[0].recall_status, expected, 'state.items 同步 recall_status');
    assert.deepEqual(refreshed, ['k-r']);
  }
});

test('M1: result card validity badge uses validityLabel for null/undefined/valid', () => {
  const item = { knowledge_id: 'k1', kind: 'concept', title: 'T', summary: 'S', grounding: 'single_source' };
  const nullCard = searchMod.createResultCard({ ...item, validity: null }, 1);
  const undefCard = searchMod.createResultCard({ ...item, validity: undefined }, 1);
  const validCard = searchMod.createResultCard({ ...item, validity: 'valid' }, 1);
  assert.equal(nullCard.querySelector('.validity-badge').textContent, '有效期未知');
  assert.equal(undefCard.querySelector('.validity-badge').textContent, '未提供');
  assert.equal(validCard.querySelector('.validity-badge').textContent, '有效期内');
});

test('M2: clear filters resets kind, memoryScope and scope-select to legacy and re-runs server search without memory_scope', async () => {
  const searchBodies = [];
  globalThis.fetch = async (url, init) => {
    const text = String(url);
    if (text.endsWith('/search')) {
      searchBodies.push(JSON.parse(init.body));
      return makeResponse({
        operation_id: 'op-clear', snapshot_id: 'snap-1', cache: 'miss', audit_status: 'ok',
        slice: { items: [], next_cursor: null, coverage: { returned: 0, omitted: 0, complete: true } },
        candidate_root: { hash: 'h' }, fusion_root: { hash: 'f' }, trace: { stages: [] },
      });
    }
    if (text.includes('/scene/')) {
      return makeResponse({ operation_id: 'op-clear', snapshot_id: 'snap-1', splat_count: 0, edge_count: 0, projection: 'deterministic_search_slice_v2', splats: [], edges: [] });
    }
    throw new Error(`unexpected fetch ${text}`);
  };
  const { state } = stateMod;
  state.query = '完全无命中关键词';
  state.kind = 'assertion';
  state.memoryScope = { scope_type: 'harness', scope_id: 'dsh' };
  state.items = [];
  document.getElementById('scope-select').value = 'harness';

  searchMod.renderResults();
  const clearBtn = document.getElementById('results').querySelectorAll('button')
    .find((b) => b.getAttribute('data-empty-action') === 'clear_filters');
  assert.ok(clearBtn, '空结果应渲染清除筛选按钮');
  clearBtn.click();
  await tick(30);

  assert.equal(state.kind, 'all');
  assert.equal(state.memoryScope, null);
  assert.equal(document.getElementById('scope-select').value, 'legacy');
  assert.ok(searchBodies.length >= 1, '清除筛选后调用 runSearch 发起服务端请求');
  assert.ok(!('memory_scope' in searchBodies[searchBodies.length - 1]), '重新请求不携带 memory_scope');
});
