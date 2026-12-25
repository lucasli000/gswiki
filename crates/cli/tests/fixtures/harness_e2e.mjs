// C4 real end-to-end client driver: TS SDK MSP -> HTTP capture/consolidate -> real host.js active/shadow.
// Invoked by crates/cli/tests/harness_e2e.rs with:
//   node --experimental-strip-types harness_e2e.mjs <baseUrl> <dataRoot> <repoRoot> <kw1Id> <dormantTailId>
// Token is read from <dataRoot>/owner.token and is NEVER printed.

import { readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [baseUrl, dataRoot, repoRoot, kw1Id, dormantTailId] = process.argv.slice(2);
if (!baseUrl || !dataRoot || !repoRoot || !kw1Id || !dormantTailId) {
  process.stderr.write("C4_NODE_USAGE: expected 5 arguments\n");
  process.exit(2);
}

const token = readFileSync(path.join(dataRoot, "owner.token"), "utf8").trim();

function assert(cond, message) {
  if (!cond) throw new Error(`C4_ASSERT: ${message}`);
}

function sanitize(error) {
  let text = String(error?.stack || error?.message || error);
  if (token) text = text.split(token).join("<redacted>");
  return text.slice(0, 3000);
}

async function httpJson(method, pathname, body) {
  const headers = { authorization: `Bearer ${token}` };
  if (body !== undefined) headers["content-type"] = "application/json";
  const response = await fetch(`${baseUrl}${pathname}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(10000),
  });
  const text = await response.text();
  if (!response.ok) {
    throw new Error(`HTTP ${method} ${pathname} failed: status=${response.status} bodyBytes=${text.length}`);
  }
  try {
    return JSON.parse(text);
  } catch {
    throw new Error(`HTTP ${method} ${pathname} non-JSON response: status=${response.status}`);
  }
}

function readJsonl(file) {
  try {
    return readFileSync(file, "utf8")
      .split("\n")
      .filter((line) => line.trim().length > 0)
      .map((line) => JSON.parse(line));
  } catch (error) {
    throw new Error(`failed reading host log (non-sensitive summary): ${error.code ?? "parse"}`);
  }
}

function makeCtxCapture() {
  const handlers = {};
  return {
    handlers,
    ctx: {
      on(event, fn) {
        (handlers[event] ||= []).push(fn);
      },
    },
  };
}

async function main() {
  const sdkUrl = pathToFileURL(path.join(repoRoot, "sdk/typescript/gswiki_msp.ts")).href;
  const hostUrl = pathToFileURL(path.join(repoRoot, "plugin/dsh-gswiki-memory/host.js")).href;
  const { GSWiki } = await import(sdkUrl);
  const { apply } = await import(hostUrl);

  const wiki = new GSWiki("ts-e2e-harness", {
    url: baseUrl,
    token,
    timeoutMs: 10000,
    sessionId: "ts-e2e-session",
    agentId: "ts-e2e-agent",
  });

  // 1. TS SDK context with explicit global memory_scope; deterministic decision, fresh operation.
  const scope = { scope_type: "global", scope_id: "" };
  const contextOptions = { memoryScope: scope, memoryLimit: 5, maxChars: 1200, dueLimit: 0 };
  const ctx1 = await wiki.context("QuasarPrefixKvStable", contextOptions);
  assert(typeof ctx1.operation_id === "string" && ctx1.operation_id.length > 0, "ctx1 operation_id missing");
  assert(typeof ctx1.decision_id === "string" && ctx1.decision_id.length > 0, "ctx1 decision_id missing");
  assert(Array.isArray(ctx1.rendered_ids), "ctx1 rendered_ids must be an array");
  assert(ctx1.rendered_ids.length > 0, "ctx1 rendered_ids unexpectedly empty");
  assert(ctx1.rendered_ids.includes(kw1Id), "ctx1 did not render published QuasarPrefixKvStable object");

  const ctx2 = await wiki.context("QuasarPrefixKvStable", contextOptions);
  assert(ctx2.decision_id === ctx1.decision_id, "same request must keep decision_id");
  assert(ctx2.operation_id !== ctx1.operation_id, "second request must mint new operation_id");
  assert(
    Array.isArray(ctx2.rendered_ids) && ctx2.rendered_ids.length > 0,
    "ctx2 rendered_ids must be non-empty for MCP step",
  );

  // 2. exposed -> duplicate replay -> opened -> applied -> ignored_unrendered -> wrong scope rejected.
  const accessBase = {
    operation_id: ctx1.operation_id,
    decision_id: ctx1.decision_id,
    memory_scope: scope,
  };
  if (ctx1.rank_state_epoch !== null && ctx1.rank_state_epoch !== undefined) {
    accessBase.rank_state_epoch = ctx1.rank_state_epoch;
  }

  const exposedFirst = await wiki.exposed({ ...accessBase, knowledge_ids: ctx1.rendered_ids });
  assert(exposedFirst.inserted >= 1, `first exposed inserted=${exposedFirst.inserted}`);
  const exposedReplay = await wiki.exposed({ ...accessBase, knowledge_ids: ctx1.rendered_ids });
  assert(exposedReplay.inserted === 0, "replay exposed must have inserted=0");
  assert(exposedReplay.duplicate >= 1, "replay exposed must report duplicate>=1");

  const openedRes = await wiki.opened({
    ...accessBase,
    knowledge_ids: [ctx1.rendered_ids[0]],
    event_id: "c4-ts-opened-evt-1",
    occurred_at: new Date().toISOString(),
  });
  assert(openedRes.inserted + openedRes.duplicate >= 1, "opened feedback failed");

  const appliedRes = await wiki.applied({
    ...accessBase,
    knowledge_ids: [ctx1.rendered_ids[0]],
    event_id: "c4-ts-applied-evt-1",
    occurred_at: new Date().toISOString(),
  });
  assert(appliedRes.inserted + appliedRes.duplicate >= 1, "applied feedback failed");

  assert(!ctx1.rendered_ids.includes(dormantTailId), "dormant tail id must not be in rendered_ids");
  const tailRes = await wiki.exposed({ ...accessBase, knowledge_ids: [dormantTailId] });
  assert(tailRes.ignored_unrendered === 1, `expected ignored_unrendered=1, got ${tailRes.ignored_unrendered}`);
  assert(tailRes.inserted === 0, "unrendered tail must produce inserted=0");

  let wrongScopeRejected = false;
  let wrongScopeCode = null;
  try {
    await wiki.exposed({
      ...accessBase,
      memory_scope: { scope_type: "harness", scope_id: "scope-b" },
      knowledge_ids: [ctx1.rendered_ids[0]],
    });
  } catch (error) {
    wrongScopeRejected = true;
    wrongScopeCode = String(error?.code ?? error?.name ?? "Error").slice(0, 60);
  }
  assert(wrongScopeRejected, "exposure under wrong scope B unexpectedly succeeded");

  // 3. Cross-harness write via HTTP capture (twice for fact corroboration=2) + consolidate.
  const crossKeyword = "QuasarCrossSettleEcho";
  const captureBody = {
    content: "QuasarCrossSettleEcho records a settled cross-harness observation for durable recall.",
    kind: "fact",
    subject: crossKeyword,
    session_id: "ts-capture-session",
    harness_id: "ts-capture-harness",
  };
  const cap1 = await httpJson("POST", "/api/v1/memory/capture", captureBody);
  const cap2 = await httpJson("POST", "/api/v1/memory/capture", captureBody);
  assert(cap1.capture_id === cap2.capture_id, "duplicate capture must reuse capture_id");
  assert(cap2.corroborations >= 2, `expected corroborations>=2, got ${cap2.corroborations}`);
  const consolidated = await httpJson("POST", "/api/v1/memory/consolidate", { dry_run: false });
  assert(consolidated.promoted >= 1, `consolidate promoted=${consolidated.promoted}`);
  const promotedRows = await httpJson("GET", "/api/v1/memory/captures?status=promoted&limit=50");
  const promotedRow = Array.isArray(promotedRows)
    ? promotedRows.find((row) => typeof row.content === "string" && row.content.includes(crossKeyword))
    : null;
  const crossKnowledgeId = promotedRow?.knowledge_id;
  assert(typeof crossKnowledgeId === "string" && crossKnowledgeId.length > 0, "promoted capture knowledge_id missing");

  // 4. Real host.js apply() in active and shadow modes.
  process.env.GSWIKI_DATA_DIR = dataRoot;
  delete process.env.GSWIKI_OWNER_TOKEN;
  const hostInject = {
    scope: "corpus",
    allowlist: null,
    memoryLimit: 3,
    maxChars: 1200,
    sessionMaxChars: 3600,
    cooldownTurns: 0,
    memoryScope: { scope_type: "global", scope_id: "" },
  };

  const activeLog = path.join(dataRoot, "host-active-log.jsonl");
  const activeCapture = makeCtxCapture();
  apply(activeCapture.ctx, {
    url: baseUrl,
    mode: "active",
    logFile: activeLog,
    requestTimeoutMs: 10000,
    inject: hostInject,
  });
  const activePreStep = (activeCapture.handlers["agent/pre-step"] || [])[0];
  assert(typeof activePreStep === "function", "active host did not register agent/pre-step");
  const baseMessages = [{ role: "user", content: "QuasarTokenBudgetControl" }];
  const activeOut = await activePreStep(
    {
      agent: { id: "e2e-agent", session: { header: { id: "e2e-session" } } },
      messages: baseMessages,
      turn: 1,
      step: 1,
    },
    async () => ({ kind: "enter", messages: baseMessages }),
  );
  assert(Array.isArray(activeOut?.messages), "active pre-step returned non-array messages");
  assert(activeOut.messages.length === baseMessages.length + 1, "active mode must append exactly 1 message");
  const lastMessage = activeOut.messages[activeOut.messages.length - 1];
  const injectedText = Array.isArray(lastMessage.content)
    ? lastMessage.content.map((block) => block?.text ?? "").join("")
    : String(lastMessage.content ?? "");
  assert(injectedText.trim().length > 0, "active appended message text must be non-empty");
  const activeContentHash = createHash("sha256").update(injectedText, "utf8").digest("hex");
  const activeUtf8Bytes = Buffer.byteLength(injectedText, "utf8");

  const activeRecords = readJsonl(activeLog);
  const activeErrors = activeRecords.filter((record) => record.ev === "exposure-error");
  assert(activeErrors.length === 0, `host active logged exposure-error count=${activeErrors.length}`);
  const exposureRecord = activeRecords.find((record) => record.ev === "exposure-recorded");
  assert(exposureRecord && exposureRecord.mode === "active", "host active missing exposure-recorded log");
  assert(typeof exposureRecord.operationId === "string", "exposure-recorded missing operationId");
  assert(exposureRecord.count >= 1, "exposure-recorded count must be >=1");
  const injectLog = activeRecords.find((record) => record.ev === "inject");
  assert(injectLog && injectLog.contentHash === activeContentHash, "returned text hash != host inject contentHash");

  const shadowLog = path.join(dataRoot, "host-shadow-log.jsonl");
  const shadowCapture = makeCtxCapture();
  apply(shadowCapture.ctx, {
    url: baseUrl,
    mode: "shadow",
    logFile: shadowLog,
    requestTimeoutMs: 10000,
    inject: hostInject,
  });
  const shadowPreStep = (shadowCapture.handlers["agent/pre-step"] || [])[0];
  assert(typeof shadowPreStep === "function", "shadow host did not register agent/pre-step");
  const shadowBase = [{ role: "user", content: "QuasarPrefixKvStable" }];
  const shadowOut = await shadowPreStep(
    {
      agent: { id: "e2e-agent", session: { header: { id: "e2e-session-shadow" } } },
      messages: shadowBase,
      turn: 1,
      step: 1,
    },
    async () => ({ kind: "enter", messages: shadowBase }),
  );
  assert(Array.isArray(shadowOut?.messages), "shadow pre-step returned non-array messages");
  assert(shadowOut.messages.length === shadowBase.length, "shadow mode must not append messages");
  const shadowRecords = readJsonl(shadowLog);
  assert(shadowRecords.some((record) => record.ev === "shadow"), "shadow mode did not simulate context.request");
  assert(!shadowRecords.some((record) => record.ev === "exposure-recorded"), "shadow logged exposure-recorded");

  process.stdout.write(
    `${JSON.stringify({
      tsOperationId: ctx1.operation_id,
      tsRenderedCount: ctx1.rendered_ids.length,
      exposedFirstInserted: exposedFirst.inserted,
      exposedReplayDuplicate: exposedReplay.duplicate,
      tailIgnoredUnrendered: tailRes.ignored_unrendered,
      wrongScopeCode,
      tsSecond: {
        operationId: ctx2.operation_id,
        decisionId: ctx2.decision_id,
        rankStateEpoch: ctx2.rank_state_epoch ?? null,
        firstRenderedId: ctx2.rendered_ids[0],
      },
      crossKeyword,
      crossKnowledgeId,
      crossCorroborations: cap2.corroborations,
      crossConsolidatedPromoted: consolidated.promoted,
      host: {
        activeOperationId: exposureRecord.operationId,
        activeExposureCount: exposureRecord.count,
        activeContentHash,
        activeUtf8Bytes,
        shadowInjectedEvents: shadowRecords.filter((record) => record.ev === "shadow").length,
      },
    })}\n`,
  );
}

main().catch((error) => {
  process.stderr.write(`C4_NODE_FAIL: ${sanitize(error)}\n`);
  process.exit(1);
});
