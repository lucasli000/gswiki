import { test, before } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, writeFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const here = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(here, '..');
const tscBin = join(webDir, 'node_modules', '.bin', 'tsc');
const require = createRequire(import.meta.url);

let present;
let layout;
let outDir;

before(() => {
  outDir = mkdtempSync(join(tmpdir(), 'gswiki-ux-deep-test-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  execFileSync(
    tscBin,
    [
      join(webDir, 'src', 'present.ts'),
      join(webDir, 'src', 'workbench-layout.ts'),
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
  assert.ok(existsSync(join(outDir, 'present.js')));
  present = require(join(outDir, 'present.js'));
  layout = require(join(outDir, 'workbench-layout.js'));
});

test('formatLocalDateTime removes ISO T and milliseconds and keeps invalid strings safe', () => {
  const out = present.formatLocalDateTime('2027-02-01T00:00:00.607Z');
  assert.match(out, /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}$/);
  assert.ok(!out.includes('T') && !out.includes('.607'));
  assert.equal(present.formatLocalDateTime('not-a-date'), 'not-a-date');
  assert.equal(present.formatLocalDateTime(''), '');
});

test('formatConfigSourceText never renders literal undefined when config_path missing', () => {
  assert.ok(!present.formatConfigSourceText({}).includes('undefined'));
  assert.ok(!present.formatConfigSourceText({ config_path: '  ' }).includes('undefined'));
  assert.equal(present.formatConfigSourceText({ config_path: '/data/config.toml' }), '配置文件：/data/config.toml');
});

test('isEditableTarget detects inputs, textareas, selects and contenteditable elements', () => {
  assert.equal(layout.isEditableTarget({ tagName: 'INPUT' }), true);
  assert.equal(layout.isEditableTarget({ tagName: 'textarea' }), true);
  assert.equal(layout.isEditableTarget({ tagName: 'SELECT' }), true);
  assert.equal(layout.isEditableTarget({ tagName: 'DIV', isContentEditable: true }), true);
  assert.equal(layout.isEditableTarget({ tagName: 'BUTTON' }), false);
  assert.equal(layout.isEditableTarget(null), false);
});

test('main.ts "/" shortcut ignores editable targets and modifier combos', () => {
  const src = readFileSync(join(webDir, 'src', 'main.ts'), 'utf8');
  assert.ok(src.includes('!isEditableTarget(event.target)'), 'slash shortcut must check isEditableTarget');
  assert.ok(src.includes('!event.metaKey && !event.ctrlKey && !event.altKey'), 'slash shortcut must skip modifier combos');
});

test('CSS declares dark/light color-scheme and readable typography overrides', () => {
  const css = readFileSync(join(webDir, 'src', 'styles.css'), 'utf8');
  assert.ok(css.includes('color-scheme: dark;'), 'dark theme color-scheme declared');
  assert.ok(css.includes('color-scheme: light;'), 'light theme color-scheme declared');
  const idx = css.lastIndexOf('.proposal-badge {');
  assert.ok(idx > 0, 'proposal-badge override exists');
  const rule = css.slice(idx, css.indexOf('}', idx) + 1);
  const fsMatch = rule.match(/font-size:\s*(\d+(?:\.\d+)?)px/);
  assert.ok(fsMatch && Number(fsMatch[1]) >= 10, 'proposal-badge font-size must be >=10px');
});
