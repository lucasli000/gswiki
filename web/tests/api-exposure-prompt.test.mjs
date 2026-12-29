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

let apiMod;
let outDir;

before(() => {
  outDir = mkdtempSync(join(tmpdir(), 'gswiki-api-prompt-test-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  execFileSync(
    tscBin,
    [
      join(webDir, 'src', 'api.ts'),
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
  assert.ok(existsSync(join(outDir, 'api.js')));
  globalThis.window = { setTimeout, clearTimeout };
  apiMod = require(join(outDir, 'api.js'));
});

function jsonResponse(status, body = { error: 'EPERM: test' }) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  };
}

test('exposure wiring uses suppressUnauthorizedPrompt so background 403 never opens login dialog', async () => {
  const prevFetch = globalThis.fetch;
  let promptCount = 0;
  apiMod.setUnauthorizedHandler(() => { promptCount += 1; });

  try {
    globalThis.fetch = async () => jsonResponse(403, { error: 'EPERM: this principal lacks the required capability' });
    await assert.rejects(
      apiMod.postJson('/search/op1/exposed', { knowledge_ids: ['k1'] }, { suppressUnauthorizedPrompt: true }),
      (err) => err instanceof apiMod.ApiError && err.status === 403,
    );
    assert.equal(promptCount, 0, 'suppressed background 403 must not invoke global login handler');

    // Default user-facing writes still surface the login prompt on 401/403.
    await assert.rejects(apiMod.postJson('/workbench/inquiries', { query: 'hello' }));
    assert.equal(promptCount, 1, 'default mutating 403 should still invoke login handler');

    // Exposure-style chain: suppressed postJson + caller-side catch ignores 403 without login prompt.
    await apiMod
      .postJson('/search/op_exposed/exposed', { knowledge_ids: ['kno_1'] }, { suppressUnauthorizedPrompt: true })
      .catch((error) => {
        if (error?.status === 401 || error?.status === 403) return;
        throw error;
      });
    assert.equal(promptCount, 1, 'exposure chain 403 must be swallowed without login prompt');
  } finally {
    apiMod.setUnauthorizedHandler(null);
    globalThis.fetch = prevFetch;
    rmSync(outDir, { recursive: true, force: true });
  }
});

test('workbench-features exposure callback in source is wired with suppressUnauthorizedPrompt', () => {
  const src = readFileSync(join(webDir, 'src', 'workbench-features.ts'), 'utf8');
  const blockStart = src.indexOf('const onSearchRendered = createSearchExposureHandler(');
  assert.ok(blockStart > 0, 'exposure handler wiring exists');
  const block = src.slice(blockStart, blockStart + 320);
  assert.ok(block.includes('suppressUnauthorizedPrompt: true'), 'exposure send callback suppresses global login prompt');
});
