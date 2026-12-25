import { test, before } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(here, '..');
const tscBin = join(webDir, 'node_modules', '.bin', 'tsc');
const srcFile = join(webDir, 'src', 'present.ts');

let present;
let compileError = null;

before(async () => {
  const outDir = mkdtempSync(join(tmpdir(), 'gswiki-present-'));
  try {
    execFileSync(tscBin, [
      srcFile,
      '--target', 'ES2022',
      '--module', 'ES2022',
      '--moduleResolution', 'node',
      '--skipLibCheck',
      '--outDir', outDir,
    ], { stdio: 'pipe' });
  } catch (err) {
    compileError = err;
    throw new Error(`present.ts 编译失败（模块缺失或类型错误）: ${err.stdout?.toString() || err.message}`);
  }
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'module' }));
  present = await import(pathToFileURL(join(outDir, 'present.js')).href);
});

test('present.ts compiles as standalone pure ESM', () => {
  assert.equal(compileError, null);
  assert.ok(present);
});

test('groundingLabel maps facts and never claims 已核验', () => {
  const { groundingLabel } = present;
  assert.equal(groundingLabel('unsupported'), '无证据');
  assert.equal(groundingLabel('none'), '无证据');
  assert.equal(groundingLabel(''), '无证据');
  assert.equal(groundingLabel(null), '无证据');
  assert.equal(groundingLabel(undefined), '无证据');
  assert.equal(groundingLabel('single_source'), '单一来源');
  assert.equal(groundingLabel('corroborated'), '交叉佐证');
  assert.equal(groundingLabel('well_corroborated'), '交叉佐证');
  assert.equal(groundingLabel('sourced'), '有来源');
  assert.equal(groundingLabel('confirmed'), '用户确认');
  assert.equal(groundingLabel('user_confirmed'), '用户确认');
  assert.equal(groundingLabel('single_source', { conflicted: true }), '存在冲突');
  assert.equal(groundingLabel(null, { conflicted: true }), '存在冲突');
  assert.equal(groundingLabel('legacy_custom_value'), 'legacy_custom_value');
  assert.equal(groundingLabel('verified'), 'verified');
});

test('validityLabel distinguishes unknown, expired and undefined', () => {
  const { validityLabel } = present;
  assert.equal(validityLabel('valid'), '有效期内');
  assert.ok(validityLabel('invalid').includes('已失效'));
  assert.equal(validityLabel('unknown'), '有效期未知');
  assert.equal(validityLabel(''), '有效期未知');
  assert.equal(validityLabel(null), '有效期未知');
  assert.equal(validityLabel(undefined), '未提供');
  assert.notEqual(validityLabel('unknown'), validityLabel('invalid'));
});

test('lifecycle, recall and review labels include short explanations and 未提供 for null', () => {
  const { lifecycleLabel, recallStatusLabel, reviewStatusLabel } = present;
  for (const v of [null, undefined, '']) {
    assert.equal(lifecycleLabel(v), '未提供');
    assert.equal(recallStatusLabel(v), '未提供');
    assert.equal(reviewStatusLabel(v), '未提供');
  }
  for (const v of ['active', 'hidden', 'retracted']) {
    assert.ok(lifecycleLabel(v).length > v.length || /[一-龥]/.test(lifecycleLabel(v)));
  }
  for (const v of ['active', 'cooling', 'dormant', 'retired']) {
    assert.match(recallStatusLabel(v), /[一-龥]/);
  }
  assert.notEqual(recallStatusLabel('dormant'), recallStatusLabel('retired'));
  for (const v of ['due', 'scheduled', 'retired']) {
    assert.match(reviewStatusLabel(v), /[一-龥]/);
  }
});

test('jobStateLabel handles timeout tri-state and query errors', () => {
  const { jobStateLabel } = present;
  assert.equal(jobStateLabel('queued'), '仍在运行');
  assert.equal(jobStateLabel('running'), '仍在运行');
  assert.equal(jobStateLabel('queued', true), '仍在运行，可稍后回来查看');
  assert.equal(jobStateLabel('running', true), '仍在运行，可稍后回来查看');
  assert.equal(jobStateLabel('succeeded'), '已完成');
  assert.equal(jobStateLabel('failed', true, 'timeout'), '已失败');
  assert.equal(jobStateLabel('cancelled'), '已取消');
  assert.equal(jobStateLabel('mystery', true, 'poll timeout'), '状态未知');
  assert.equal(jobStateLabel(null, false, 'HTTP 500'), '状态未知');
});

test('searchScopeSummary distinguishes null, global and specific scopes', () => {
  const { searchScopeSummary } = present;
  assert.equal(searchScopeSummary(null), '未指定范围（兼容检索）');
  assert.equal(searchScopeSummary(undefined), '未指定范围（兼容检索）');
  assert.equal(searchScopeSummary({ scope_type: 'global', scope_id: '*' }), '全局范围');
  const custom = searchScopeSummary({ scope_type: 'agent', scope_id: 'coder-1' });
  assert.ok(custom.includes('agent') && custom.includes('coder-1'));
  assert.notEqual(custom, searchScopeSummary(null));
  assert.notEqual(custom, searchScopeSummary({ scope_type: 'global', scope_id: '*' }));
});

test('emptySearchAdvice and sourceMissingReason give safe recovery actions', () => {
  const { emptySearchAdvice, sourceMissingReason } = present;
  const advice = emptySearchAdvice('abc def', { scope_type: 'agent', scope_id: 'a1' }, 'assertion');
  assert.ok(advice.title.length > 0);
  assert.ok(advice.detail.includes('agent') && advice.detail.includes('a1'));
  for (const action of ['clear_filters', 'shorten_query', 'import']) {
    assert.ok(advice.actions.includes(action), `missing action ${action}`);
  }
  assert.ok(!advice.actions.some((a) => a.includes('delete') || a.includes('remove')));
  assert.equal(
    sourceMissingReason(404),
    '未找到该知识的原文映射，可能是关系断言或尚未投影为文档',
  );
  assert.match(sourceMissingReason(500), /重试/);
  assert.match(sourceMissingReason(503), /重试/);
});

test('rankExplanation returns fixed 6 rows and 未提供 for all null signals without mislabeling 0', () => {
  const { rankExplanation } = present;
  const empty = rankExplanation({
    directRelevance: null,
    matchRoutes: null,
    grounding: null,
    usability: null,
    validity: null,
    memoryKind: null,
    feedback: null,
    dedupe: null,
  });
  assert.equal(empty.length, 6);
  for (const row of empty) {
    assert.equal(row.value, '未提供');
  }
  const empty2 = rankExplanation({});
  assert.ok(empty2.every((r) => r.value === '未提供'));

  const filled = rankExplanation({
    directRelevance: 0,
    matchRoutes: [],
    grounding: 'single_source',
    usability: 'usable',
    validity: 'valid',
    memoryKind: 'fact',
    feedback: '有帮助',
    dedupe: 'none',
  });
  assert.equal(filled.length, 6);
  assert.ok(!filled[0].value.includes('未提供'), 'directRelevance=0 must not be treated as missing');
  assert.ok(!filled[0].value.includes('低质量'));
  assert.ok(!filled.some((r) => r.value.includes('低质量')));
  assert.ok(filled[2].value.includes('有效期内'));

  const emptyRoutes = rankExplanation({ matchRoutes: [] });
  assert.equal(emptyRoutes[0].value, '未提供');
});

test('lineDiff handles additions, removals, unchanged and edge cases', () => {
  const { lineDiff } = present;
  const diff = lineDiff('line1\nold line\nline3', 'line1\nnew line\nextra\nline3');
  assert.ok(diff.some((d) => d.type === 'removed' && d.text === 'old line'));
  assert.ok(diff.some((d) => d.type === 'added' && d.text === 'new line'));
  assert.ok(diff.some((d) => d.type === 'added' && d.text === 'extra'));
  assert.ok(diff.some((d) => d.type === 'same' && d.text === 'line1'));
  const rebuilt = diff
    .filter((d) => d.type !== 'removed')
    .map((d) => d.text)
    .join('\n');
  assert.equal(rebuilt, 'line1\nnew line\nextra\nline3');
  assert.deepEqual(lineDiff('', ''), []);
  assert.ok(Array.isArray(lineDiff('', 'a\nb')));
  assert.ok(Array.isArray(lineDiff('a\nb', '')));
});

test('no label output ever contains forbidden wording 已核验 or 永久删除', () => {
  const { groundingLabel, validityLabel, lifecycleLabel, recallStatusLabel, reviewStatusLabel, jobStateLabel } = present;
  const samples = [];
  for (const g of [null, undefined, '', 'unsupported', 'none', 'single_source', 'corroborated', 'well_corroborated', 'sourced', 'confirmed', 'user_confirmed', 'verified', 'custom']) {
    samples.push(groundingLabel(g), groundingLabel(g, { conflicted: true }));
  }
  for (const v of [undefined, null, '', 'valid', 'invalid', 'unknown', 'expired', 'other']) {
    samples.push(validityLabel(v));
  }
  for (const v of [null, undefined, '', 'active', 'hidden', 'retracted', 'retired', 'cooling', 'dormant', 'due', 'scheduled']) {
    samples.push(lifecycleLabel(v), recallStatusLabel(v), reviewStatusLabel(v));
  }
  for (const s of ['queued', 'running', 'succeeded', 'failed', 'cancelled', null, undefined, 'other']) {
    samples.push(jobStateLabel(s), jobStateLabel(s, true, 'timeout'));
  }
  for (const text of samples) {
    assert.ok(!text.includes('已核验'), `forbidden 已核验 in: ${text}`);
    assert.ok(!text.includes('永久删除'), `forbidden 永久删除 in: ${text}`);
  }
});
