import { test, before } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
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
  outDir = mkdtempSync(join(tmpdir(), 'gswiki-http-error-test-'));
  writeFileSync(join(outDir, 'package.json'), JSON.stringify({ type: 'commonjs' }));
  execFileSync(
    tscBin,
    [
      join(webDir, 'src', 'api.ts'),
      '--target', 'ES2022', '--module', 'CommonJS', '--moduleResolution', 'node',
      '--lib', 'ES2022,DOM', '--strict', '--esModuleInterop', '--skipLibCheck',
      '--rootDir', join(webDir, 'src'), '--outDir', outDir,
    ],
    { cwd: webDir, stdio: 'pipe' },
  );
  globalThis.window = { setTimeout, clearTimeout };
  apiMod = require(join(outDir, 'api.js'));
});

function realLikeResponse(status, rawText, parsedJson) {
  const ok = status >= 200 && status < 300;
  return {
    ok,
    status,
    text: async () => rawText,
    clone() { return { text: async () => rawText }; },
    json: async () => {
      if (parsedJson !== undefined) return parsedJson;
      return JSON.parse(rawText);
    },
  };
}

test('axum plain-text 422 body surfaces specific field reason in Chinese message', async () => {
  const prevFetch = globalThis.fetch;
  globalThis.fetch = async () => realLikeResponse(
    422,
    'Failed to deserialize the JSON body into the target type: missing field `query` at line 1 column 2',
  );
  try {
    await assert.rejects(
      apiMod.postJson('/workbench/inquiries', {}),
      (err) => err instanceof apiMod.ApiError
        && err.status === 422
        && err.message.includes('missing field')
        && err.message.startsWith('请求参数格式不符'),
    );
  } finally {
    globalThis.fetch = prevFetch;
  }
});

test('JSON error body and legacy json-only mocks remain unchanged', async () => {
  const prevFetch = globalThis.fetch;
  try {
    globalThis.fetch = async () => realLikeResponse(400, '{"error":"locator query parameter is required"}', { error: 'locator query parameter is required' });
    await assert.rejects(apiMod.api('/workbench/blast-radius'), (err) => err.message === 'locator query parameter is required');

    // Legacy test mock without clone/text methods:
    globalThis.fetch = async () => ({ ok: false, status: 500, json: async () => ({ error: 'boom' }) });
    await assert.rejects(apiMod.api('/x'), (err) => err.message === 'boom');
  } finally {
    globalThis.fetch = prevFetch;
    rmSync(outDir, { recursive: true, force: true });
  }
});

test('HTML proxy error body is tag-stripped and non-leaking', () => {
  const msg = apiMod.friendlyHttpErrorText('<html><body>Bad Gateway from upstream</body></html>', 502);
  assert.ok(!msg.includes('<') && !msg.includes('>'));
  assert.ok(msg.includes('Bad Gateway'));
  const parseMsg = apiMod.friendlyHttpErrorText('Failed to parse the request body as JSON: key must be a string at line 1 column 2', 400);
  assert.ok(parseMsg.startsWith('JSON 格式错误：') && parseMsg.includes('key must be a string'));
});
