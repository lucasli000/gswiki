import { test, before } from 'node:test';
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
let governance;
let jobsPanel;
let importPanel;
let harness;
let present;
let workbenchFeatures;

before(() => {
  const outDir = mkdtempSync(join(tmpdir(), 'gswiki-workbench-features-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  try {
    execFileSync(
      tscBin,
      [
        'src/present.ts',
        'src/review-panel.ts',
        'src/governance-panel.ts',
        'src/jobs-panel.ts',
        'src/import-panel.ts',
        'src/harness-panel.ts',
        'src/workbench-features.ts',
        '--target', 'ES2022',
        '--module', 'commonjs',
        '--moduleResolution', 'node',
        '--lib', 'ES2022,DOM',
        '--strict',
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
    if (!onlyThreeAddon || !existsSync(join(outDir, 'governance-panel.js')) || !existsSync(join(outDir, 'workbench-features.js'))) {
      throw new Error(`目标模块编译失败（RED）: ${diagnostics || err.message}`);
    }
  }
  review = require(join(outDir, 'review-panel.js'));
  governance = require(join(outDir, 'governance-panel.js'));
  jobsPanel = require(join(outDir, 'jobs-panel.js'));
  importPanel = require(join(outDir, 'import-panel.js'));
  harness = require(join(outDir, 'harness-panel.js'));
  present = require(join(outDir, 'present.js'));
  workbenchFeatures = require(join(outDir, 'workbench-features.js'));
});

test('EventIdRegistry reuses pending event_id, isolates keys, and clears after completion', () => {
  let seq = 0;
  const ids = new review.EventIdRegistry(() => `evt-${++seq}`);
  const first = ids.get('review:k1');
  assert.equal(first, 'evt-1');
  assert.equal(ids.get('review:k1'), 'evt-1', 'same item retry must reuse event_id');
  assert.equal(ids.get('review:k2'), 'evt-2');
  assert.equal(ids.peek('review:k1'), 'evt-1');
  ids.clear('review:k1');
  assert.equal(ids.peek('review:k1'), undefined, 'successful review must clear stored event_id');
  assert.equal(ids.get('review:k1'), 'evt-3', 'next review round uses a fresh event_id');
});

test('review hides summary before expand, enables rating after expand, and keeps event_id on failure', async () => {
  const secretSummary = '这是展开后才能看见的正文摘要 secret-body';
  const session = new review.ReviewSession([
    { knowledge_id: 'k1', title: '前缀缓存稳定性', review_status: 'due' },
  ]);

  const beforeExpand = review.reviewCardViewModel(session.items[0], session);
  assert.equal(beforeExpand.ratingEnabled, false);
  assert.equal(beforeExpand.summary, null);
  assert.ok(!JSON.stringify(beforeExpand).includes(secretSummary));

  await session.expand('k1', async (id) => {
    assert.equal(id, 'k1');
    return { payload: { summary: secretSummary } };
  });
  const expanded = review.reviewCardViewModel(session.items[0], session);
  assert.equal(expanded.ratingEnabled, true);
  assert.ok(expanded.summary.includes(secretSummary));

  assert.equal(review.QUALITY_LABELS[0], '0 完全没记住');
  assert.ok(!review.QUALITY_LABELS[0].includes('退休'));
  assert.equal(review.reviewDueAt({ due_at: '2027-01-01T00:00:00Z' }), '2027-01-01T00:00:00Z');
  assert.equal(review.reviewDueAt({ state: { due_at: '2027-01-02T00:00:00Z' } }), '2027-01-02T00:00:00Z');

  const bodies = [];
  let failFirst = true;
  const sendReview = async (body) => {
    bodies.push(body);
    if (failFirst) {
      failFirst = false;
      throw new Error('network down');
    }
    return { due_at: '2027-01-05T00:00:00Z' };
  };

  await assert.rejects(
    session.submitReview('k1', 0, sendReview, { occurredAt: '2026-12-24T10:00:00.000Z' }),
    /network down/,
  );
  assert.equal(session.items.length, 1, 'failed review keeps item');
  assert.equal(bodies[0].quality, 0);
  assert.ok(bodies[0].event_id);

  const dueAt = await session.submitReview('k1', 0, sendReview, { occurredAt: '2026-12-24T10:01:00.000Z' });
  assert.equal(dueAt, '2027-01-05T00:00:00Z');
  assert.equal(bodies.length, 2);
  assert.equal(bodies[1].event_id, bodies[0].event_id, 'retry after failure reuses same event_id');
  assert.equal(session.attemptEventId('k1'), undefined, 'success clears attempt event_id');
  assert.equal(session.items.length, 0, 'successful review removes item');
});

test('ReviewSession blocks concurrent double submit for the same item', async () => {
  const session = new review.ReviewSession([{ knowledge_id: 'k2', title: '并发项' }]);
  await session.expand('k2', async () => ({ payload: { summary: '展开摘要内容' } }));
  let calls = 0;
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  const send = async () => {
    calls += 1;
    await gate;
    return { state: { due_at: '2027-01-06T00:00:00Z' } };
  };
  const first = session.submitReview('k2', 4, send);
  await assert.rejects(
    session.submitReview('k2', 4, send),
    /正在提交/,
  );
  assert.equal(calls, 1);
  release();
  await first;
  assert.equal(session.items.length, 0);
});

test('dueRequestPath and harness review payload carry explicit scope without breaking legacy', () => {
  assert.equal(review.dueRequestPath(null), '/memory/due');
  assert.equal(review.dueRequestPath({ scope_type: 'harness', scope_id: 'dsh' }), '/memory/due?scope_type=harness&scope_id=dsh');
  assert.equal(review.dueRequestPath({ scope_type: 'global', scope_id: 'ignored' }), '/memory/due?scope_type=global&scope_id=');
  const body = review.buildReviewBody({
    quality: 3,
    eventId: 'evt-scope',
    occurredAt: '2026-12-24T10:00:00.000Z',
    memoryScope: { scope_type: 'harness', scope_id: 'dsh' },
  });
  assert.equal(body.harness_id, 'dsh');
  assert.deepEqual(body.memory_scope, { scope_type: 'harness', scope_id: 'dsh' });
  assert.equal(body.quality, 3);
});

test('governance keeps reviewDrafts across switches, builds lineDiff and disables gated publish button', () => {
  const state = { reviewDrafts: {}, query: '保留查询', selectedId: 'kno-selected', leftTab: 'governance' };
  governance.setReviewDraft(state, 'p1', '请先补充独立证据');
  assert.equal(governance.getReviewDraft(state, 'p1'), '请先补充独立证据');
  governance.setReviewDraft(state, 'p2', '另一条草稿');
  assert.equal(governance.getReviewDraft(state, 'p1'), '请先补充独立证据');
  assert.equal(state.query, '保留查询');
  assert.equal(state.selectedId, 'kno-selected');

  const badProposal = {
    proposal_id: 'p1',
    kind: 'summary',
    status: 'proposed',
    dataset_split: 'validation',
    payload: { knowledge_id: 'k1', summary: '新摘要第一行\n新摘要第二行' },
    validation_errors: ['summary must contain 8..=500 characters'],
  };
  const gate = governance.governanceGate(badProposal);
  assert.equal(gate.canPublish, false);
  assert.ok(gate.reason.includes('summary must contain'));
  const fakeButton = { disabled: false };
  governance.applyGovernanceGate(fakeButton, badProposal);
  assert.equal(fakeButton.disabled, true);
  governance.applyGovernanceGate(fakeButton, { ...badProposal, validation_errors: [] });
  assert.equal(fakeButton.disabled, false);
  const authorGate = governance.governanceGate(
    { ...badProposal, validation_errors: [], actor: 'remote:author' },
    'remote:author',
  );
  assert.equal(authorGate.canPublish, false);
  assert.ok(authorGate.reason.includes('作者与审核者需分离'));
  assert.equal(
    governance.governanceGate(
      { ...badProposal, validation_errors: [], actor: 'remote:author' },
      'remote:reviewer',
    ).canPublish,
    true,
  );

  const diff = governance.buildProposalSummaryDiff('旧摘要第一行\n保留行', '新摘要第一行\n保留行');
  assert.ok(diff.some((line) => line.type === 'removed' && line.text === '旧摘要第一行'));
  assert.ok(diff.some((line) => line.type === 'added' && line.text === '新摘要第一行'));

  const rel = { payload: { subject_id: 's1', object_id: 'o1' }, subject_id: 'top-s' };
  assert.equal(governance.proposalEndpointIds(rel).subjectId, 's1');
  assert.equal(governance.proposalEndpointIds(rel).objectId, 'o1');
  assert.ok(governance.proposalRiskText('merge').length > 10);
  assert.ok(governance.proposalRiskText('prune').includes('审计'));
});

test('jobs progress parser, action flags, and timeout tri-state never confuse failure with running', () => {
  const parsed = jobsPanel.parseJobProgress('{"stage":"evidence","completed":2,"total":4,"label":"证据写入"}');
  assert.equal(parsed.stage, 'evidence');
  assert.equal(parsed.label, '证据写入');
  assert.ok(parsed.text.includes('证据写入'));
  assert.equal(jobsPanel.parseJobProgress('not-json').text, 'not-json');
  assert.equal(jobsPanel.parseJobProgress('{"foo":1}').text, '{"foo":1}');
  assert.equal(jobsPanel.parseJobProgress('done').text, '已完成');

  assert.deepEqual(jobsPanel.jobActionFlags({ state: 'queued' }), { canCancel: true, canRetry: false, canReattach: true });
  assert.deepEqual(jobsPanel.jobActionFlags({ state: 'running' }), { canCancel: true, canRetry: false, canReattach: true });
  assert.equal(jobsPanel.jobActionFlags({ state: 'failed' }).canRetry, true);
  assert.equal(jobsPanel.jobActionFlags({ state: 'cancelled' }).canRetry, true);
  assert.equal(jobsPanel.jobActionFlags({ state: 'succeeded' }).canRetry, false);

  const runningMsg = jobsPanel.jobTimeoutMessage('running', 'poll timeout');
  assert.ok(runningMsg.includes('仍在运行'));
  assert.ok(runningMsg.includes('左侧任务列表'));
  const failedMsg = jobsPanel.jobTimeoutMessage('failed', 'boom');
  assert.ok(failedMsg.includes('已失败'));
  assert.ok(!failedMsg.includes('仍在运行'));
  const unknownMsg = jobsPanel.jobTimeoutMessage('mystery', 'HTTP 500');
  assert.ok(unknownMsg.includes('状态未知'));
  assert.ok(!unknownMsg.includes('作业列表'));
});

test('pollExistingJob reattaches via GET only and reports timeout tri-state', async () => {
  const calls = [];
  const clock = [0, 0, 10, 25];
  const result = await jobsPanel.pollExistingJob('job_1', {
    api: async (path, init) => {
      calls.push({ path, method: init?.method ?? 'GET' });
      return { job_id: 'job_1', kind: 'eval.run', state: 'running', progress: 'halfway', error: null };
    },
  }, {
    timeoutMs: 20,
    intervalMs: 1,
    now: () => clock.shift() ?? 30,
    sleep: async () => {},
  });
  assert.ok(calls.length >= 2);
  assert.ok(calls.every((c) => c.method === 'GET' && c.path === '/jobs/job_1'), 'reattach must not create a new job');
  assert.equal(result.timedOut, true);
  assert.ok(result.message.includes('仍在运行'));

  const failed = await jobsPanel.pollExistingJob('job_2', {
    api: async () => ({ job_id: 'job_2', state: 'failed', error: 'parse failed' }),
  }, { sleep: async () => {} });
  assert.equal(failed.timedOut, false);
  assert.ok(failed.message.includes('已失败'));
});

test('import progress maps exactly four ordered stages, failure stage and synthetic result label', () => {
  const mapped = importPanel.mapImportProgress(
    '{"stage":"evidence","completed":2,"total":4,"label":"证据提取"}',
  );
  assert.deepEqual(mapped.stages.map((s) => s.key), ['parse', 'evidence', 'index', 'searchable']);
  assert.deepEqual(mapped.stages.map((s) => s.label), ['解析', '证据', '索引', '可检索']);
  assert.deepEqual(mapped.stages.map((s) => s.status), ['done', 'active', 'pending', 'pending']);
  assert.equal(mapped.percent, 50);
  assert.equal(mapped.label, '证据提取');

  const failed = importPanel.mapImportProgress('{"stage":"index","completed":3,"total":4}', 'failed');
  assert.deepEqual(failed.stages.map((s) => s.status), ['done', 'done', 'failed', 'pending']);
  const unknownFailure = importPanel.mapImportProgress('failed');
  assert.equal(unknownFailure.currentStage, 'unknown');
  assert.ok(unknownFailure.label.includes('失败阶段未提供'));
  const finished = importPanel.mapImportProgress('"done"', 'succeeded');
  assert.ok(finished.stages.every((s) => s.status === 'done'));
  assert.equal(finished.percent, 100);

  const summary = importPanel.importResultSummary({
    result: {
      first_knowledge_id: 'kno_first',
      query_hint: '前缀缓存稳定性',
      source_kind: 'synthetic',
    },
  });
  assert.equal(summary.firstKnowledgeId, 'kno_first');
  assert.equal(summary.queryHint, '前缀缓存稳定性');
  assert.equal(summary.sourceLabel, '合成示例数据');
});

test('harness helpers tolerate array/wrapper captures and extract promoted ids without HTML', () => {
  const captures = harness.normalizeCaptures({ captures: [{ capture_id: 'c1', content: '观察内容', status: 'pending' }] });
  assert.equal(captures.length, 1);
  assert.ok(harness.captureSummaryText(captures[0]).includes('观察内容'));
  const ids = harness.extractConsolidationKnowledgeIds({ knowledge_ids: ['k1', 'k2'] });
  assert.deepEqual(ids, ['k1', 'k2']);
  assert.deepEqual(
    harness.extractConsolidationKnowledgeIds({
      promoted_knowledge_ids: ['kno_promoted'],
      knowledge_ids: ['kno_legacy'],
    }),
    ['kno_promoted'],
  );
  assert.deepEqual(
    harness.extractConsolidationKnowledgeIds({ result: { promoted_knowledge_ids: ['kno_inner'] } }),
    ['kno_inner'],
  );
  assert.ok(harness.formatConsolidateReport({ promoted: 2, skipped: 1, expired: 0, merged: 0 }, true).includes('预演'));
  assert.ok(present.lineDiff('a', 'b').length >= 2);
});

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
  const parts = selector.trim().split('.').filter(Boolean);
  if (selector.trim().startsWith('.')) return parts.every((p) => el.classList.contains(p));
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

function makeFakeDocument(ids, initialClasses = {}) {
  const doc = {
    nodes: new Map(),
    createElement(tag) { return new FakeElement(tag, doc); },
    createTextNode(text) { const n = new FakeElement('#text', doc); n.textContent = text; return n; },
    getElementById(id) { return doc.nodes.get(id) ?? null; },
    querySelector(selector) {
      for (const node of doc.nodes.values()) {
        if (matchesSelector(node, selector)) return node;
      }
      return null;
    },
  };
  for (const id of ids) {
    const el = new FakeElement('div', doc);
    el.id = id;
    if (initialClasses[id]) el.className = initialClasses[id];
    doc.nodes.set(id, el);
  }
  return doc;
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 5));

test('DOM review flow: title+badge only until expand, rating disables while pending and removes card', async () => {
  const doc = makeFakeDocument(
    ['review-list', 'review-empty', 'review-scope-note', 'refresh-due-button'],
    { 'review-empty': 'empty-note hidden' },
  );
  const bodies = [];
  const deps = {
    document: doc,
    state: { memoryScope: { scope_type: 'harness', scope_id: 'dsh' } },
    api: async (path) => {
      if (path.startsWith('/memory/due')) return [{ knowledge_id: 'k1', title: '复习标题', state: {} }];
      if (path === '/canonical/k1') return { payload: { summary: '展开后的秘密正文摘要' } };
      throw new Error(`unexpected GET ${path}`);
    },
    postJson: async (path, body) => {
      bodies.push({ path, body });
      return { due_at: '2027-02-01T00:00:00Z', review_status: 'scheduled' };
    },
  };
  review.mountReviewPanel(deps);
  await review.refreshDuePanel(deps);
  const list = doc.getElementById('review-list');
  assert.ok(list.textContent.includes('复习标题'));
  assert.ok(list.textContent.includes('复习状态'));
  assert.ok(!list.textContent.includes('秘密正文摘要'));

  const expand = list.querySelector('.review-expand-button');
  expand.onclick();
  await tick();
  assert.ok(list.textContent.includes('展开后的秘密正文摘要'));
  const ratingButtons = list.querySelectorAll('.review-quality');
  assert.equal(ratingButtons.length, 6);
  assert.equal(ratingButtons[0].textContent, '0 完全没记住');

  ratingButtons[3].onclick();
  assert.ok(list.querySelectorAll('.review-quality').every((b) => b.disabled), 'buttons disabled in-flight');
  await tick();
  assert.equal(bodies.length, 1);
  assert.equal(bodies[0].path, '/memory/k1/review');
  assert.equal(bodies[0].body.quality, 3);
  assert.deepEqual(bodies[0].body.memory_scope, { scope_type: 'harness', scope_id: 'dsh' });
  assert.ok(!list.textContent.includes('复习标题'), 'reviewed card removed');
  const { formatLocalDateTime } = present;
  assert.ok(list.textContent.includes(`下次复习：${formatLocalDateTime('2027-02-01T00:00:00Z')}`), '下次复习显示本地格式化时间而非原始 ISO');
  assert.ok(!list.textContent.includes('2027-02-01T00:00:00'), '下次复习不再包含原始 T 分隔 ISO');
});

test('DOM governance flow: unhides panel, keeps draft in reviewDrafts and disables gated publish', async () => {
  const doc = makeFakeDocument(
    ['workbench-proposal-list', 'governance-detail-panel', 'changeset-panel', 'tab-overview', 'tab-evidence'],
    { 'governance-detail-panel': 'hidden', 'changeset-panel': 'hidden', 'tab-evidence': 'tab-pane hidden' },
  );
  const proposal = {
    proposal_id: 'p1', kind: 'summary', status: 'proposed', dataset_split: 'train',
    payload: { knowledge_id: 'k1', summary: '新的候选摘要' },
    validation_errors: ['evidence insufficient'], quality: { score: 0.4 },
  };
  const postCalls = [];
  const state = { reviewDrafts: { p1: '原有草稿' }, selectedId: 'keep-selected', query: 'keep-query' };
  const deps = {
    document: doc,
    state,
    api: async (path) => {
      if (path.startsWith('/workshop/proposals')) return { items: [proposal] };
      if (path.startsWith('/evidence/')) return [];
      return { payload: { summary: '当前旧摘要' } };
    },
    postJson: async (...args) => { postCalls.push(args); return {}; },
  };
  governance.mountGovernancePanel(deps);
  await governance.refreshGovernancePanel(deps);
  assert.ok(doc.getElementById('workbench-proposal-list').textContent.includes('summary'));
  assert.ok(doc.getElementById('workbench-proposal-list').textContent.includes('train'));

  await governance.openGovernanceProposal('p1', deps);
  const panel = doc.getElementById('governance-detail-panel');
  assert.equal(panel.classList.contains('hidden'), false);
  const applyButton = panel.querySelector('.apply-proposal');
  assert.equal(applyButton.disabled, true);
  assert.ok(panel.querySelector('.validation-errors').textContent.includes('evidence insufficient'));
  assert.ok(panel.querySelector('.proposal-diff').textContent.includes('新的候选摘要'));
  const textarea = panel.querySelector('textarea');
  assert.equal(textarea.value, '原有草稿');
  textarea.value = '补充后的审核意见';
  textarea.oninput();
  assert.equal(state.reviewDrafts.p1, '补充后的审核意见');
  applyButton.onclick();
  await tick();
  assert.equal(postCalls.length, 0, 'gated publish button never posts apply');
  assert.equal(state.selectedId, 'keep-selected');
});

test('DOM governance apply shows inner changeset, evidence excerpts, tab switching and back buttons', async () => {
  const doc = makeFakeDocument(
    ['workbench-proposal-list', 'governance-detail-panel', 'changeset-panel', 'tab-overview', 'tab-evidence'],
    { 'governance-detail-panel': 'hidden', 'changeset-panel': 'hidden', 'tab-evidence': 'tab-pane hidden' },
  );
  const proposal = {
    proposal_id: 'p-apply-ok', kind: 'relation', status: 'proposed', dataset_split: 'train',
    actor: 'remote:author',
    payload: { subject_id: 'k1', object_id: 'k2', rationale: '有独立证据支持' },
    evidence_ids: ['evi-1', 'evi-2'],
    validation_errors: [],
  };
  const selected = [];
  const deps = {
    document: doc,
    state: { selectedId: 'keep-me' },
    selectKnowledge: (id) => selected.push(id),
    api: async (path) => {
      if (path.startsWith('/workshop/proposals')) return { items: [proposal] };
      if (path === '/session') return { authenticated: true, token_id: 'reviewer-token' };
      if (path === '/evidence/k1') {
        return { chains: [{ evidence: [{ excerpt: '证据原文：支持投影关系', locator: '第3段', source_id: 'src-9' }] }] };
      }
      if (path.startsWith('/canonical/')) return { payload: { summary: '摘要' } };
      throw new Error(`unexpected GET ${path}`);
    },
    postJson: async (path) => {
      assert.equal(path, '/workshop/proposals/p-apply-ok/apply');
      return {
        proposal_id: 'p-apply-ok', status: 'applied',
        result: { changeset_id: 'cs-123', status: 'committed', head_revisions: ['r1', 'r2'] },
      };
    },
  };
  await governance.refreshGovernancePanel(deps);
  await governance.openGovernanceProposal('p-apply-ok', deps);
  const panel = doc.getElementById('governance-detail-panel');
  const changeset = doc.getElementById('changeset-panel');
  assert.equal(doc.getElementById('tab-overview').classList.contains('hidden'), true);
  assert.equal(doc.getElementById('tab-evidence').classList.contains('hidden'), true);
  assert.equal(changeset.classList.contains('hidden'), true);
  assert.ok(panel.querySelector('.governance-back-button'));
  assert.ok(panel.querySelector('.governance-evidence').textContent.includes('证据原文：支持投影关系'));
  assert.ok(panel.querySelector('.governance-evidence').textContent.includes('第3段'));
  assert.ok(panel.querySelector('.governance-evidence').textContent.includes('evi-1'));

  await panel.querySelector('.apply-proposal').onclick();
  assert.equal(changeset.classList.contains('hidden'), false);
  assert.equal(panel.classList.contains('hidden'), true);
  assert.equal(doc.getElementById('tab-overview').classList.contains('hidden'), true);
  assert.equal(doc.getElementById('tab-evidence').classList.contains('hidden'), true);
  assert.ok(changeset.textContent.includes('cs-123'));
  assert.ok(!changeset.textContent.includes('proposal_id'), 'render inner changeset, not outer ProposalRecord wrapper');
  assert.equal(deps.state.selectedId, 'keep-me');

  changeset.querySelector('.governance-back-button').onclick();
  assert.equal(changeset.classList.contains('hidden'), true);
  assert.equal(doc.getElementById('tab-overview').classList.contains('hidden'), false);
  assert.equal(doc.getElementById('tab-evidence').classList.contains('hidden'), true);
  assert.deepEqual(selected, ['keep-me']);
});

test('DOM governance unknown actor warns and apply 400 rejection stays in role=alert banner', async () => {
  const doc = makeFakeDocument(
    ['workbench-proposal-list', 'governance-detail-panel', 'changeset-panel', 'tab-overview', 'tab-evidence'],
    { 'governance-detail-panel': 'hidden', 'tab-evidence': 'tab-pane hidden' },
  );
  const proposal = {
    proposal_id: 'p-self-unknown', kind: 'summary', status: 'proposed', dataset_split: 'test',
    actor: 'author-one', payload: { knowledge_id: 'k1', summary: '足够长度的新摘要候选' },
    validation_errors: [],
  };
  const deps = {
    document: doc,
    state: {},
    api: async (path) => {
      if (path.startsWith('/workshop/proposals')) return { items: [proposal] };
      if (path === '/session') return { authenticated: false, enabled: false };
      if (path.startsWith('/evidence/')) throw new Error('evidence offline');
      return { payload: { summary: '旧摘要' } };
    },
    postJson: async () => { throw new Error('HTTP 400 reviewer must differ from the bound proposal author'); },
  };
  await governance.refreshGovernancePanel(deps);
  await governance.openGovernanceProposal('p-self-unknown', deps);
  const panel = doc.getElementById('governance-detail-panel');
  assert.ok(panel.querySelector('.governance-evidence').textContent.includes('证据原文读取失败'));
  assert.ok(panel.textContent.includes('审核身份未确认'));
  const applyButton = panel.querySelector('.apply-proposal');
  assert.equal(applyButton.disabled, false);
  await applyButton.onclick();
  const alert = panel.querySelector('.apply-error');
  assert.equal(alert.getAttribute('role'), 'alert');
  assert.ok(alert.textContent.includes('reviewer must differ from the bound proposal author'));
});

test('search exposure reporter dedupes per operation, skips hidden tab, and silences 403/401', async () => {
  const doc = makeFakeDocument(['left-tab-search'], { 'left-tab-search': 'left-pane' });
  const calls = [];
  const handler = workbenchFeatures.createSearchExposureHandler(
    async (path, body) => { calls.push({ path, body }); return {}; },
    doc,
    () => null,
  );
  handler({ detail: { operationId: 'op-exp-1', ids: ['k1', 'k2'] } });
  handler({ detail: { operationId: 'op-exp-1', ids: ['k2'] } });
  handler({ detail: { operationId: 'op-exp-1', ids: ['k2', 'k3'] } });
  await tick();
  assert.equal(calls.length, 2);
  assert.deepEqual(calls[0].body.knowledge_ids, ['k1', 'k2']);
  assert.deepEqual(calls[1].body.knowledge_ids, ['k3']);

  doc.getElementById('left-tab-search').classList.add('hidden');
  handler({ detail: { operationId: 'op-exp-1', ids: ['k4'] } });
  handler({ detail: { operationId: 'op-exp-2', ids: ['k5'] } });
  await tick();
  assert.equal(calls.length, 2, 'hidden search tab does not report rendered ids');

  const warnings = [];
  const originalWarn = console.warn;
  console.warn = (...args) => warnings.push(args);
  try {
    const denied = workbenchFeatures.createSearchExposureHandler(
      async () => { throw Object.assign(new Error('HTTP 403 forbidden'), { status: 403 }); },
      doc,
    );
    doc.getElementById('left-tab-search').classList.remove('hidden');
    denied({ detail: { operationId: 'op-exp-3', ids: ['k9'] } });
    await tick();
    assert.equal(warnings.length, 0);
  } finally {
    console.warn = originalWarn;
  }
});

test('DOM harness renders promoted_knowledge_ids as clickable knowledge buttons', async () => {
  const doc = makeFakeDocument([
    'consolidate-dry-run-button', 'consolidate-run-button', 'captures-list',
    'harness-status', 'harness-decision-summary',
  ]);
  const chosen = [];
  const deps = {
    document: doc,
    state: { query: '测试' },
    confirm: () => true,
    selectKnowledge: (id) => chosen.push(id),
    api: async (path) => {
      if (path.startsWith('/memory/captures')) return [];
      throw new Error(`unexpected GET ${path}`);
    },
    postJson: async (path) => {
      if (path === '/memory/consolidate') {
        return { promoted: 1, promoted_knowledge_ids: ['kno_new_1'], knowledge_ids: ['kno_old'] };
      }
      if (path === '/memory/context') return { should_inject: false, items: [] };
      throw new Error(`unexpected POST ${path}`);
    },
  };
  harness.mountHarnessPanel(deps);
  await doc.getElementById('consolidate-dry-run-button').onclick();
  await tick();
  await tick();
  const buttons = doc.getElementById('harness-status').querySelectorAll('.promoted-id-button');
  assert.equal(buttons.length, 1);
  assert.equal(buttons[0].textContent, 'kno_new_1');
  buttons[0].onclick();
  assert.deepEqual(chosen, ['kno_new_1']);
});

test('DOM import keeps failed JSON stage, delays success close, and close cancels stale poll', async () => {
  const ids = [
    'import-open-button', 'import-dialog', 'import-form', 'import-filename', 'import-text',
    'import-submit-button', 'import-close-button', 'demo-load-button', 'import-progress',
    'welcome-demo-button', 'welcome-import-button', 'search-input', 'search-form', 'memory-action-status',
  ];
  const makeDeps = (apiImpl, extra = {}) => ({
    document: makeFakeDocument(ids, { 'import-dialog': 'import-dialog hidden' }),
    intervalMs: 1,
    successCloseDelayMs: 0,
    api: apiImpl,
    postJson: async () => ({ job_id: 'job-x' }),
    ...extra,
  });
  const failedDocDeps = makeDeps(async () => ({
    job_id: 'job-x', state: 'failed', progress: '{"stage":"index","completed":3,"total":4}', error: 'disk full',
  }));
  failedDocDeps.document.getElementById('import-text').value = '失败阶段测试正文';
  importPanel.mountImportPanel(failedDocDeps);
  failedDocDeps.document.getElementById('import-form').onsubmit({ preventDefault() {} });
  await tick();
  const failedText = failedDocDeps.document.getElementById('import-progress').textContent;
  assert.ok(failedText.includes('索引'), failedText);
  assert.ok(!failedText.includes('解析 · 失败'), failedText);

  const slowDoc = makeFakeDocument(ids, { 'import-dialog': 'import-dialog hidden' });
  slowDoc.getElementById('import-text').value = '延迟关闭测试正文';
  let releaseDelay;
  const sleeps = [];
  importPanel.mountImportPanel({
    document: slowDoc,
    intervalMs: 1,
    successCloseDelayMs: 30,
    sleep: (ms) => {
      sleeps.push(ms);
      if (ms === 30) return new Promise((resolve) => { releaseDelay = resolve; });
      return Promise.resolve();
    },
    api: async () => ({
      job_id: 'job-x', state: 'succeeded', progress: 'done',
      result: { first_knowledge_id: 'k-slow', query_hint: '延迟' },
    }),
    postJson: async () => ({ job_id: 'job-x' }),
  });
  slowDoc.getElementById('import-open-button').onclick();
  slowDoc.getElementById('import-form').onsubmit({ preventDefault() {} });
  await tick();
  assert.ok(sleeps.includes(30));
  assert.equal(slowDoc.getElementById('import-dialog').classList.contains('hidden'), false, 'dialog stays visible during success delay');
  releaseDelay();
  await tick();
  assert.equal(slowDoc.getElementById('import-dialog').classList.contains('hidden'), true);

  const cancelDoc = makeFakeDocument(ids, { 'import-dialog': 'import-dialog' });
  cancelDoc.getElementById('import-text').value = '轮询取消测试正文';
  let pollCalls = 0;
  let releasePoll;
  const pollGate = new Promise((resolve) => { releasePoll = resolve; });
  importPanel.mountImportPanel({
    document: cancelDoc,
    intervalMs: 2,
    successCloseDelayMs: 0,
    api: async () => {
      pollCalls += 1;
      await pollGate;
      return { job_id: 'job-x', state: 'running', progress: '{"stage":"parse","completed":1,"total":4}' };
    },
    postJson: async () => ({ job_id: 'job-x' }),
  });
  cancelDoc.getElementById('import-form').onsubmit({ preventDefault() {} });
  await tick();
  cancelDoc.getElementById('import-close-button').onclick();
  releasePoll();
  await new Promise((resolve) => setTimeout(resolve, 25));
  assert.equal(pollCalls, 1, 'closing dialog stops stale polling loop');
});

test('DOM detail applied flow posts exposed before memory.access and keeps snapshot order', async () => {
  const doc = makeFakeDocument(
    ['feedback-helpful', 'feedback-unhelpful', 'feedback-applied', 'feedback-correct',
      'recall-retire', 'recall-dormant', 'recall-resume', 'memory-action-status'],
  );
  const calls = [];
  const deps = {
    document: doc,
    state: {
      selectedId: 'k1', query: '缓存',
      memoryScope: null,
      detail: { knowledge_id: 'k1', payload: { name: '缓存知识' } },
      outcome: {
        operation_id: 'op-1', decision_id: 'dec-1', rank_state_epoch: 9,
        slice: { items: [{ knowledge_id: 'k1', title: '缓存知识' }, { knowledge_id: 'k2' }] },
      },
    },
    api: async () => ({}),
    postJson: async (path, body) => { calls.push({ path, body }); return { ok: true }; },
  };
  review.bindDetailMemoryActions(deps);
  const appliedButton = doc.getElementById('feedback-applied');
  await appliedButton.onclick();
  assert.equal(calls[0].path, '/search/op-1/exposed');
  assert.deepEqual(calls[0].body, { knowledge_ids: ['k1'], memory_scope: null });
  assert.equal(calls[1].path, '/msp');
  assert.equal(calls[1].body.event, 'memory.access');
  assert.equal(calls[1].body.payload.action, 'applied');
  assert.equal(calls[1].body.payload.decision_id, 'dec-1');
  assert.equal(doc.getElementById('memory-action-status').textContent, '已记录采用归因；新查询使用新排序，当前快照顺序不变');
  assert.deepEqual(deps.state.outcome.slice.items.map((i) => i.knowledge_id), ['k1', 'k2']);
});

test('detail feedback keeps occurred_at on retry, sends restore separately and labels opinion mailbox honestly', async () => {
  const doc = makeFakeDocument(
    ['feedback-helpful', 'feedback-unhelpful', 'feedback-applied', 'feedback-correct',
      'recall-retire', 'recall-dormant', 'recall-resume', 'recall-restore', 'memory-action-status'],
  );
  const calls = [];
  let failApplied = true;
  const deps = {
    document: doc,
    confirm: () => true,
    state: {
      selectedId: 'k-retired', query: '缓存', memoryScope: null,
      detail: { knowledge_id: 'k-retired', payload: { name: '退休项' } },
      outcome: {
        operation_id: 'op-r', decision_id: 'dec-r', rank_state_epoch: 4,
        slice: { items: [{ knowledge_id: 'k-retired', title: '退休项' }] },
      },
    },
    api: async () => ({}),
    postJson: async (path, body) => {
      calls.push({ path, body });
      if (path === '/msp' && body.event === 'memory.access' && failApplied) {
        failApplied = false;
        throw new Error('temporary network failure');
      }
      return { ok: true };
    },
  };
  review.bindDetailMemoryActions(deps);

  await doc.getElementById('feedback-applied').onclick();
  await doc.getElementById('feedback-applied').onclick();
  const appliedCalls = calls.filter((c) => c.body?.event === 'memory.access');
  assert.equal(appliedCalls.length, 2);
  assert.equal(appliedCalls[0].body.payload.event_id, appliedCalls[1].body.payload.event_id);
  assert.equal(
    appliedCalls[0].body.payload.occurred_at,
    appliedCalls[1].body.payload.occurred_at,
    'same retry event_id must also keep its occurred_at',
  );

  await doc.getElementById('recall-resume').onclick();
  await doc.getElementById('recall-restore').onclick();
  const recallCalls = calls.filter((c) => c.path.includes('/recall'));
  assert.deepEqual(recallCalls.map((c) => c.body.action), ['resume', 'restore']);

  await doc.getElementById('feedback-helpful').onclick();
  assert.ok(doc.getElementById('memory-action-status').textContent.includes('不改变排序'));
});

test('DOM import flow posts import body, polls job, closes dialog, searches and selects first knowledge', async () => {
  const ids = [
    'import-open-button', 'import-dialog', 'import-form', 'import-filename', 'import-text',
    'import-submit-button', 'import-close-button', 'demo-load-button', 'import-progress',
    'welcome-demo-button', 'welcome-import-button', 'search-input', 'search-form', 'memory-action-status',
  ];
  const doc = makeFakeDocument(ids, { 'import-dialog': 'import-dialog hidden' });
  const searchForm = doc.getElementById('search-form');
  let submitCount = 0;
  searchForm.requestSubmit = () => { submitCount += 1; };
  doc.getElementById('import-filename').value = 'notes.md';
  doc.getElementById('import-text').value = '前缀缓存稳定性正文';
  const events = [];
  const originalWindow = globalThis.window;
  globalThis.window = { dispatchEvent: (event) => { events.push(event); } };
  try {
    let poll = 0;
    const postBodies = [];
    const deps = {
      document: doc,
      intervalMs: 1,
      successCloseDelayMs: 0,
      api: async (path) => {
        assert.equal(path, '/jobs/job-import-1');
        poll += 1;
        if (poll === 1) return { job_id: 'job-import-1', state: 'running', progress: '{"stage":"parse","completed":1,"total":4,"label":"解析"}' };
        return {
          job_id: 'job-import-1', state: 'succeeded', progress: 'done',
          result: { first_knowledge_id: 'kno-first', query_hint: '前缀缓存稳定性', source_kind: 'synthetic' },
        };
      },
      postJson: async (path, body) => {
        postBodies.push({ path, body });
        return { job_id: 'job-import-1', state: 'queued' };
      },
    };
    importPanel.mountImportPanel(deps);
    doc.getElementById('import-open-button').onclick();
    assert.equal(doc.getElementById('import-dialog').classList.contains('hidden'), false);
    doc.getElementById('import-form').onsubmit({ preventDefault() {} });
    await tick();
    assert.equal(postBodies[0].path, '/documents/import');
    assert.deepEqual(postBodies[0].body, { filename: 'notes.md', text: '前缀缓存稳定性正文' });
    assert.equal(doc.getElementById('import-dialog').classList.contains('hidden'), true, 'dialog closed on success');
    assert.equal(doc.getElementById('search-input').value, '前缀缓存稳定性');
    assert.equal(submitCount, 1, 'search form submitted');
    assert.ok(events.some((e) => e.type === 'gswiki:select-knowledge' && e.detail?.id === 'kno-first'));
    assert.ok(doc.getElementById('memory-action-status').textContent.includes('合成示例数据'));
  } finally {
    if (originalWindow === undefined) delete globalThis.window;
    else globalThis.window = originalWindow;
  }
});
