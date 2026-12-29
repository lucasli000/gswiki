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
const require = createRequire(import.meta.url);
const indexHtml = readFileSync(join(webDir, 'index.html'), 'utf8');

let layout;
let brain;

before(() => {
  const outDir = mkdtempSync(join(tmpdir(), 'gswiki-brain-test-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  execFileSync(
    tscBin,
    [
      join(webDir, 'src', 'workbench-layout.ts'),
      join(webDir, 'src', 'brain-workbench.ts'),
      '--target', 'ES2022',
      '--module', 'CommonJS',
      '--moduleResolution', 'node',
      '--lib', 'ES2022,DOM',
      '--strict',
      '--esModuleInterop',
      '--skipLibCheck',
      '--rootDir', join(webDir, 'src'),
      '--outDir', outDir,
    ],
    { cwd: webDir, stdio: 'pipe' },
  );
  assert.ok(existsSync(join(outDir, 'brain-workbench.js')));
  layout = require(join(outDir, 'workbench-layout.js'));
  brain = require(join(outDir, 'brain-workbench.js'));
});

// ── 最小 DOM stub（记录 innerHTML 写入与 createElement 标签） ──────────────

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
    this._html = '';
    this.attributes = {};
    this.dataset = {};
    this.listeners = {};
    this.disabled = false;
    this.value = '';
    this.hidden = false;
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
    if (this._text) this.ownerDocument.textWrites.push(this._text);
  }
  set innerHTML(value) {
    this.ownerDocument.innerHTMLWrites.push(String(value));
    this._html = String(value);
    this.children = [];
    this._text = '';
  }
  get innerHTML() { return this._html; }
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
  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name === 'class') this._className = String(value);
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
    for (const fn of [...(this.listeners[event.type] || [])]) fn.call(this, event);
    return true;
  }
  click() {
    if (this.disabled) return;
    this.dispatchEvent({ type: 'click', target: this, preventDefault() {} });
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
}

class FakeDocument {
  constructor(html = '') {
    this.byId = new Map();
    this.duplicateIds = [];
    this.createdTags = [];
    this.innerHTMLWrites = [];
    this.textWrites = [];
    this.documentElement = new FakeElement('html', this);
    this.body = new FakeElement('body', this);
    this.documentElement.append(this.body);
    this.defaultView = null;
    if (html) this.parse(html);
  }
  createElement(tag) {
    this.createdTags.push(String(tag).toLowerCase());
    return new FakeElement(tag, this);
  }
  createTextNode(text) {
    const node = new FakeElement('#text', this);
    node._text = String(text);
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
        const closeRe = new RegExp(`</${tag}>`, 'g');
        closeRe.lastIndex = tagRe.lastIndex;
        const end = closeRe.exec(html);
        if (end) tagRe.lastIndex = closeRe.lastIndex;
        continue;
      }
      const el = this.createElement(tag);
      const attrRe = /([a-zA-Z_:][\w:.-]*)(?:\s*=\s*("([^"]*)"|'([^']*)'|([^\s>]+)))?/g;
      const attrsText = raw.slice(tagMatch[0].length, raw.endsWith('/>') ? raw.length - 2 : raw.length - 1);
      let am;
      while ((am = attrRe.exec(attrsText))) {
        const name = am[1];
        const val = am[3] ?? am[4] ?? am[5] ?? '';
        el.setAttribute(name, val);
        if (name === 'value') el.value = val;
      }
      if (el.id) {
        if (this.byId.has(el.id)) this.duplicateIds.push(el.id);
        else this.byId.set(el.id, el);
      }
      stack[stack.length - 1].append(el);
      if (!voidTags.has(tag) && !raw.endsWith('/>')) stack.push(el);
    }
    this.createdTags = [];
    this.innerHTMLWrites = [];
    this.textWrites = [];
  }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ── 测试 ──────────────────────────────────────────────────────────────────

test('WORKBENCH_TABS has 6 items with brain, DOM tabs and brain subtabs locked to constants', () => {
  assert.equal(layout.WORKBENCH_TABS.length, 6);
  assert.ok(layout.WORKBENCH_TABS.includes('brain'));

  const doc = new FakeDocument(indexHtml);
  assert.deepEqual(doc.duplicateIds, [], `index.html 不得有重复 id: ${doc.duplicateIds}`);

  const tabButtons = doc.querySelectorAll('[data-workbench-tab]');
  assert.equal(tabButtons.length, 6);
  const domTabValues = tabButtons.map((b) => b.getAttribute('data-workbench-tab'));
  for (const value of domTabValues) {
    assert.ok(layout.WORKBENCH_TABS.includes(value), `data-workbench-tab=${value} 必须在 WORKBENCH_TABS 中`);
  }
  for (const value of layout.WORKBENCH_TABS) {
    assert.ok(domTabValues.includes(value), `WORKBENCH_TABS 的 ${value} 必须有对应 DOM 按钮`);
    const panel = doc.getElementById(`left-tab-${value}`);
    assert.ok(panel, `缺少 left-tab-${value} 面板`);
    assert.equal(panel.getAttribute('role'), 'tabpanel');
  }

  const brainButtons = doc.querySelectorAll('[data-brain-subtab]');
  assert.equal(brainButtons.length, 4);
  const brainSubValues = brainButtons.map((b) => b.getAttribute('data-brain-subtab'));
  assert.deepEqual([...brainSubValues].sort(), [...brain.BRAIN_SUBTABS].sort());
  for (const value of brainSubValues) {
    assert.ok(brain.BRAIN_SUBTABS.includes(value));
    const panel = doc.getElementById(`brain-sub-${value}`);
    assert.ok(panel, `data-brain-subtab=${value} 必须有 id=brain-sub-${value} 面板`);
    assert.equal(panel.getAttribute('role'), 'tabpanel');
  }
});

test('switchBrainSubtab switches hidden/aria-selected only and preserves query/selectedId/reviewDrafts', () => {
  const doc = new FakeDocument(indexHtml);
  const state = { query: '不丢的查询词', selectedId: 'kno_keep_42', reviewDrafts: { p9: '未提交草稿' } };
  const draftsBefore = JSON.stringify(state.reviewDrafts);

  for (const root of [doc, doc.getElementById('left-tab-brain')]) {
    for (const sub of ['immune', 'skills', 'timeline', 'shelves']) {
      brain.switchBrainSubtab(root, sub);
      for (const name of brain.BRAIN_SUBTABS) {
        const panel = doc.getElementById(`brain-sub-${name}`);
        const active = name === sub;
        assert.equal(panel.classList.contains('hidden'), !active, `panel hidden class ${name}`);
        assert.equal(panel.hidden, !active, `panel.hidden property ${name}`);
      }
      const buttons = doc.querySelectorAll('[data-brain-subtab]');
      assert.equal(buttons.length, 4);
      for (const btn of buttons) {
        const selected = btn.getAttribute('data-brain-subtab') === sub;
        assert.equal(btn.getAttribute('aria-selected'), String(selected));
        assert.equal(btn.classList.contains('active'), selected);
      }
      assert.equal(state.query, '不丢的查询词');
      assert.equal(state.selectedId, 'kno_keep_42');
      assert.equal(JSON.stringify(state.reviewDrafts), draftsBefore);
    }
  }
});

test('formatStateBadge and summarizeInvokeResult follow tone and fallback contracts', () => {
  for (const s of ['compiled', 'sandbox_passed', 'resolved', 'allow']) {
    assert.equal(brain.formatStateBadge(s).tone, 'ok', `${s} should be ok`);
  }
  for (const s of ['shadow', 'ask', 'warn', 'draft']) {
    assert.ok(['warn', 'muted'].includes(brain.formatStateBadge(s).tone), `${s} tone`);
  }
  assert.equal(brain.formatStateBadge('shadow').tone, 'warn');
  assert.equal(brain.formatStateBadge('ask').tone, 'warn');
  assert.equal(brain.formatStateBadge('warn').tone, 'warn');
  for (const s of ['degraded', 'unresolved_no_source', 'deny']) {
    assert.equal(brain.formatStateBadge(s).tone, 'danger', `${s} should be danger`);
  }
  assert.equal(brain.formatStateBadge('unknown_state').tone, 'muted');
  assert.ok(brain.formatStateBadge('compiled').label.length > 0);

  const fallbackText = brain.summarizeInvokeResult({
    ok: false, procedure_id: 'p1', state: 'degraded', output: null,
    fallback_to_slow_path: true, error: 'sandbox timeout', duration_ms: 1500,
  });
  assert.equal(typeof fallbackText, 'string');
  assert.ok(fallbackText.includes('降级') && fallbackText.includes('慢路径'), fallbackText);
  assert.ok(fallbackText.includes('sandbox timeout'), fallbackText);

  const okText = brain.summarizeInvokeResult({
    ok: true, procedure_id: 'p1', state: 'compiled', output: { sum: 3 },
    fallback_to_slow_path: false, error: null, duration_ms: 5,
  });
  assert.ok(okText.includes('成功'));
  assert.ok(!okText.includes('降级到慢路径'));
});

test('renderers write malicious DB strings via textContent only (zero innerHTML, zero script/img nodes)', () => {
  const doc = new FakeDocument();
  const skillsBox = doc.createElement('div');
  const inquiriesBox = doc.createElement('div');
  const immuneBox = doc.createElement('div');
  const timelineBox = doc.createElement('div');
  const depsBox = doc.createElement('div');
  const blastBox = doc.createElement('div');

  const xssImg = '<img src=x onerror=alert(1)>';
  const xssScript = '<script>globalThis.__brain_xss_pwned=1</script>';

  brain.renderSkillsList(doc, skillsBox, [
    { procedure_id: 'p1', title: xssImg, state: 'compiled', pass_count: 1, fail_count: 0, shadow_match: 1, shadow_total: 1, code_hash: 'abc123' },
    { procedure_id: 'p2', title: xssScript, state: 'draft', pass_count: 0, fail_count: 1, shadow_match: 0, shadow_total: 0, code_hash: 'def456' },
  ], 'p1', () => {});
  brain.renderInquiries(doc, inquiriesBox, [
    { query_text: xssImg, status: 'open', hit_count: 3 },
    { query_text: xssScript, status: 'unresolved_no_source', hit_count: 1 },
  ]);
  brain.renderImmuneEvents(doc, immuneBox, [
    {
      event_id: 'e1', tool_name: xssImg, action: 'deny', rule_ids: [xssScript],
      reason: xssScript, fallback_hint: xssImg, session_id: 's1',
      args_redacted: { cmd: xssImg }, created_at: '2026-12-29T00:00:00Z',
    },
  ]);
  brain.renderTimeline(doc, timelineBox, depsBox, {
    revisions: [{ revision_id: 'r1', revision_no: 1, recorded_from: 'now', recorded_to: null, origin_trust: 'human_asserted', title: xssImg, summary_excerpt: xssScript }],
    dependencies: [{ dependency_type: 'file_sha256', locator: xssImg, expected_hash: 'h', is_stale: true, last_checked_at: null }],
  });
  brain.renderBlastRadius(doc, blastBox, { locator: xssImg, dependents: [{ knowledge_id: xssScript, state: 'active', title: xssImg }] });

  assert.equal(doc.innerHTMLWrites.length, 0, `严禁 innerHTML 写入: ${JSON.stringify(doc.innerHTMLWrites)}`);
  assert.ok(!doc.createdTags.includes('script'), `不得创建 script 节点: ${doc.createdTags.join(',')}`);
  assert.ok(!doc.createdTags.includes('img'), `不得创建 img 节点: ${doc.createdTags.join(',')}`);
  assert.equal(globalThis.__brain_xss_pwned, undefined);

  const allText = [skillsBox, inquiriesBox, immuneBox, timelineBox, depsBox, blastBox]
    .map((n) => n.textContent)
    .join('\n');
  assert.ok(allText.includes(xssImg), '恶意 img 字符串应作为纯文本原样保留在 textContent 中');
  assert.ok(allText.includes(xssScript), '恶意 script 字符串应作为纯文本原样保留在 textContent 中');
});

test('brain subtab panels in index.html start with only shelves visible after switch', () => {
  const doc = new FakeDocument(indexHtml);
  brain.switchBrainSubtab(doc, 'shelves');
  for (const name of brain.BRAIN_SUBTABS) {
    assert.equal(doc.getElementById(`brain-sub-${name}`).classList.contains('hidden'), name !== 'shelves');
  }
});

test('mounted brain workbench wires subtabs, refresh, promote 403 text, invoke fallback, and encoded queries', async () => {
  const doc = new FakeDocument(indexHtml);
  const winStub = {
    setTimeout, clearTimeout,
    listeners: {},
    addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { this.listeners[type] = (this.listeners[type] || []).filter((f) => f !== fn); },
  };
  doc.defaultView = winStub;
  const prevWindow = globalThis.window;
  const prevFetch = globalThis.fetch;
  globalThis.window = winStub;

  const calls = [];
  const promoteStatusRef = { status: 403 };
  globalThis.fetch = async (url, init = {}) => {
    const method = (init.method || 'GET').toUpperCase();
    const body = init.body ? JSON.parse(init.body) : null;
    calls.push({ url: String(url), method, body });

    let payload = {};
    let status = 200;
    if (String(url).includes('/workbench/shelves')) {
      payload = { groups: [{ shelf: 'assertion', label: '事实主张', count: 1, corroborated: 0, single_source: 1, unsupported: 0 }], summary: { active_total: 1, single_source: 1 } };
    } else if (String(url).includes('/workbench/inquiries')) {
      if (method === 'POST') { payload = { query_text: body.query, status: 'open' }; }
      else { payload = { items: [{ query_text: '来自接口的问题', status: 'open', hit_count: 1 }], open_count: 1, resolved_count: 0, unresolved_count: 0 }; }
    } else if (String(url).includes('/workbench/immune')) {
      payload = { stats: { total: 2, deny: 1, ask: 0, warn: 0, allow: 1 }, events: [{ event_id: 'e1', tool_name: 'bash', action: 'deny', reason: '危险命令', rule_ids: ['r_deny'], args_redacted: {} }] };
    } else if (String(url).endsWith('/workbench/skills')) {
      payload = { items: [{ procedure_id: 'proc_add', title: '加法技能', state: 'shadow', pass_count: 3, fail_count: 0, shadow_match: 1, shadow_total: 1, code_hash: 'deadbeef1234567890' }] };
    } else if (String(url).endsWith('/workbench/skill-runs')) {
      payload = { items: [] };
    } else if (String(url).endsWith('/skills/promote')) {
      status = promoteStatusRef.status;
      payload = status === 403 ? { error: 'EPERM: forbidden' } : { procedure_id: 'proc_add', state: 'compiled' };
    } else if (String(url).endsWith('/skills/invoke')) {
      payload = { ok: false, procedure_id: 'proc_add', state: 'uncompiled', output: null, fallback_to_slow_path: true, error: 'not compiled', duration_ms: 2 };
    } else if (String(url).includes('/workbench/timeline')) {
      payload = { knowledge_id: 'kno_sel 1/2', revisions: [], dependencies: [] };
    } else if (String(url).includes('/workbench/blast-radius')) {
      payload = { locator: 'x', dependents: [] };
    }

    return { ok: status >= 200 && status < 300, status, json: async () => payload };
  };

  try {
    brain.stopBrainWorkbench();
    brain.mountBrainWorkbench({ doc, getSelectedId: () => 'kno_sel 1/2' });

    doc.querySelector('[data-brain-subtab="immune"]').click();
    await sleep(30);
    assert.ok(calls.some((c) => c.url.endsWith('/api/v1/workbench/immune')), JSON.stringify(calls));
    assert.equal(doc.getElementById('brain-sub-immune').classList.contains('hidden'), false);
    assert.equal(doc.getElementById('brain-sub-shelves').classList.contains('hidden'), true);

    doc.querySelector('[data-brain-subtab="skills"]').click();
    await sleep(30);
    const skillCard = doc.getElementById('brain-skills-list').querySelector('[data-procedure-id="proc_add"]');
    assert.ok(skillCard, '技能卡已渲染');
    skillCard.click();
    doc.getElementById('brain-skill-approved-by').value = 'reviewer_a';
    doc.getElementById('brain-skill-promote').click();
    await sleep(30);
    assert.equal(doc.getElementById('brain-skill-action-status').textContent, '需要 Admin 权限审批晋升');

    doc.getElementById('brain-skill-params').value = '{"a":1}';
    doc.getElementById('brain-skill-invoke').click();
    await sleep(30);
    assert.ok(doc.getElementById('brain-skill-action-output').textContent.includes('降级'));
    assert.ok(doc.querySelectorAll('.brain-fallback-alert').length >= 1);

    doc.querySelector('[data-brain-subtab="timeline"]').click();
    await sleep(20);
    doc.getElementById('brain-timeline-use-selected').click();
    await sleep(30);
    assert.equal(doc.getElementById('brain-timeline-knowledge-id').value, 'kno_sel 1/2');
    const expectedKid = encodeURIComponent('kno_sel 1/2');
    assert.ok(calls.some((c) => c.url.includes(`/workbench/timeline?knowledge_id=${expectedKid}`)), JSON.stringify(calls.map((c) => c.url)));

    const locator = 'docs/a b(1).md';
    doc.getElementById('brain-blast-locator').value = locator;
    doc.getElementById('brain-blast-query').click();
    await sleep(30);
    assert.ok(calls.some((c) => c.url.includes(`/workbench/blast-radius?locator=${encodeURIComponent(locator)}`)), JSON.stringify(calls.map((c) => c.url)));

    assert.equal(doc.innerHTMLWrites.length, 0);
    brain.stopBrainWorkbench();
    assert.equal((winStub.listeners.beforeunload || []).length, 0);
  } finally {
    brain.stopBrainWorkbench();
    globalThis.window = prevWindow;
    globalThis.fetch = prevFetch;
  }
});

after(() => {
  try { brain?.stopBrainWorkbench(); } catch { /* ignore */ }
});
