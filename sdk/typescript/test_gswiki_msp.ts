/**
 * GSWiki MSP TypeScript SDK 单元测试。
 *
 * 零依赖：node:test + 内置 http 假服务。
 * 运行：node --experimental-strip-types --test sdk/typescript/test_gswiki_msp.ts（Node 22.6+）
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import type { AddressInfo } from "node:net";

import { GSWiki, GSWikiError, PROTOCOL } from "./gswiki_msp.ts";

interface RecordedRequest {
  method: string;
  path: string;
  auth: string | undefined;
  rawBody: string;
  body: Record<string, unknown>;
}

/** 起假服务，记录最近一次请求并按预设响应。 */
async function fakeServer(
  status = 200,
  responseBody: unknown = { result: { ok: true } },
): Promise<{ url: string; last: () => RecordedRequest; close: () => Promise<void> }> {
  let lastRequest: RecordedRequest | null = null;
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8");
      lastRequest = {
        method: req.method ?? "",
        path: req.url ?? "",
        auth: req.headers.authorization,
        rawBody: raw,
        body: raw ? JSON.parse(raw) : {},
      };
      const payload = JSON.stringify(responseBody);
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(payload);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${port}`,
    last: () => {
      assert.ok(lastRequest, "expected a recorded request");
      return lastRequest;
    },
    close: () => new Promise((resolve) => server.close(() => resolve())),
  };
}

test("send builds the full MSP envelope", async () => {
  const server = await fakeServer();
  try {
    const wiki = new GSWiki("test-harness", {
      url: server.url,
      token: "tk",
      sessionId: "s1",
      agentId: "a1",
    });
    const result = await wiki.send("signal.success", { task: "t" });
    assert.deepEqual(result, { ok: true });
    const body = server.last().body;
    assert.equal(body.protocol, PROTOCOL);
    assert.equal(body.harness, "test-harness");
    assert.equal(body.session_id, "s1");
    assert.equal(body.agent_id, "a1");
    assert.equal(body.event, "signal.success");
    assert.deepEqual(body.payload, { task: "t" });
    assert.equal(server.last().auth, "Bearer tk");
  } finally {
    await server.close();
  }
});

test("per-call session override wins", async () => {
  const server = await fakeServer();
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "", sessionId: "s1" });
    await wiki.send("context.request", {}, { sessionId: "s2" });
    assert.equal(server.last().body.session_id, "s2");
  } finally {
    await server.close();
  }
});

test("context payload carries limits and allowlist", async () => {
  const server = await fakeServer();
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "" });
    await wiki.context("处理订单", { memoryLimit: 5, allowlist: ["k1", "k2"] });
    const body = server.last().body;
    assert.equal(body.event, "context.request");
    const payload = body.payload as Record<string, unknown>;
    assert.equal(payload.prompt, "处理订单");
    assert.equal(payload.memory_limit, 5);
    assert.deepEqual(payload.allowlist, ["k1", "k2"]);
  } finally {
    await server.close();
  }
});

test("context payload carries exclude when provided", async () => {
  const server = await fakeServer();
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "" });
    await wiki.context("再问一次", { exclude: ["k1", "k2"] });
    const payload = server.last().body.payload as Record<string, unknown>;
    assert.deepEqual(payload.exclude, ["k1", "k2"]);
    assert.equal(payload.allowlist, undefined);
    // 不传 exclude 时字段必须缺席（而不是 null/空数组），与 allowlist 行为一致。
    await wiki.context("再问一次");
    const bare = server.last().body.payload as Record<string, unknown>;
    assert.equal(bare.exclude, undefined);
  } finally {
    await server.close();
  }
});

test("endSession sends lifecycle.end", async () => {
  const server = await fakeServer();
  try {
    await new GSWiki("h", { url: server.url, token: "" }).endSession();
    assert.equal(server.last().body.event, "lifecycle.end");
  } finally {
    await server.close();
  }
});

test("trailing slashes are stripped from the base url", () => {
  const wiki = new GSWiki("h", { url: "http://127.0.0.1:9/", token: "" });
  assert.equal(wiki.url, "http://127.0.0.1:9");
});

test("HTTP error maps code and message from the body", async () => {
  const server = await fakeServer(403, { error: "EFORBIDDEN: read only" });
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "bad" });
    await assert.rejects(
      wiki.send("signal.success", {}),
      (error: unknown) => {
        assert.ok(error instanceof GSWikiError);
        assert.equal(error.code, "EFORBIDDEN");
        assert.equal(error.message, "EFORBIDDEN: read only");
        assert.equal(error.status, 403);
        return true;
      },
    );
  } finally {
    await server.close();
  }
});

test("HTTP error without code prefix falls back to EHTTP", async () => {
  const server = await fakeServer(500, { error: "boom" });
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "" });
    await assert.rejects(
      wiki.send("context.request", {}),
      (error: unknown) => {
        assert.ok(error instanceof GSWikiError);
        assert.equal(error.code, "EHTTP");
        assert.equal(error.status, 500);
        return true;
      },
    );
  } finally {
    await server.close();
  }
});

test("unreachable server rejects with a fetch error", async () => {
  const wiki = new GSWiki("h", { url: "http://127.0.0.1:1", token: "", timeoutMs: 500 });
  await assert.rejects(wiki.send("context.request", {}));
});

test("explicit token beats discovery", async () => {
  const wiki = new GSWiki("h", { url: "http://x", token: "  explicit  " });
  assert.equal(await wiki.token(), "explicit");
});

test("context sends memory_scope only when non-null and never derives it", async () => {
  const server = await fakeServer();
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "", sessionId: "s1", agentId: "a1" });
    const scope = { scope_type: "session", scope_id: "s1" };
    await wiki.context("q", { memoryScope: scope });
    assert.deepEqual(
      (server.last().body.payload as Record<string, unknown>).memory_scope,
      scope,
    );
    for (const memoryScope of [undefined, null]) {
      await wiki.context("q", { memoryScope });
      const payload = server.last().body.payload as Record<string, unknown>;
      assert.equal("memory_scope" in payload, false);
    }
    await wiki.context("q");
    assert.equal(
      "memory_scope" in (server.last().body.payload as Record<string, unknown>),
      false,
    );
  } finally {
    await server.close();
  }
});

test("review posts to the review endpoint with exact fields and stable replay body", async () => {
  const server = await fakeServer(200, { repetitions: 1 });
  try {
    const wiki = new GSWiki("dsh", { url: server.url, token: "tk" });
    const result = await wiki.review("kno a/中", 4, {
      memoryScope: { scope_type: "session", scope_id: "s1" },
      eventId: "ev-fixed-1",
      occurredAt: "2026-12-24T09:00:00Z",
      importance: 0.7,
    });
    assert.deepEqual(result, { repetitions: 1 });
    assert.equal(server.last().method, "POST");
    assert.equal(server.last().path, `/api/v1/memory/${encodeURIComponent("kno a/中")}/review`);
    assert.deepEqual(server.last().body, {
      quality: 4,
      harness_id: "sdk",
      memory_scope: { scope_type: "session", scope_id: "s1" },
      event_id: "ev-fixed-1",
      occurred_at: "2026-12-24T09:00:00Z",
      importance: 0.7,
    });
    const firstRaw = server.last().rawBody;
    await wiki.review("kno a/中", 4, {
      memoryScope: { scope_type: "session", scope_id: "s1" },
      eventId: "ev-fixed-1",
      occurredAt: "2026-12-24T09:00:00Z",
      importance: 0.7,
    });
    assert.equal(server.last().rawBody, firstRaw);

    await wiki.review("k1", 5);
    assert.deepEqual(server.last().body, { quality: 5, harness_id: "sdk" });
    await wiki.review("k1", 3, {
      memoryScope: { scope_type: "harness", scope_id: "claude" },
      eventId: "ev-fixed-2",
    });
    const generated = server.last().body;
    assert.equal(generated.harness_id, "claude");
    assert.equal(generated.event_id, "ev-fixed-2");
    assert.equal(typeof generated.occurred_at, "string");
    assert.equal("importance" in generated, false);

    await wiki.review("k1", 3, { harnessId: "custom", memoryScope: null });
    assert.deepEqual(server.last().body, { quality: 3, harness_id: "custom" });
  } finally {
    await server.close();
  }
});

test("review caches auto-generated occurredAt per eventId for byte-identical replay", async () => {
  const server = await fakeServer(200, { repetitions: 1 });
  try {
    const wiki = new GSWiki("dsh", { url: server.url, token: "tk" });
    await wiki.review("k1", 4, { eventId: "ev-auto-cache-1" });
    const firstRaw = server.last().rawBody;
    await new Promise((resolve) => setTimeout(resolve, 5));
    await wiki.review("k1", 4, { eventId: "ev-auto-cache-1" });
    assert.equal(server.last().rawBody, firstRaw);

    // Explicit occurredAt bypasses cache and is used verbatim every time.
    await wiki.review("k1", 4, { eventId: "ev-auto-cache-1", occurredAt: "2026-01-01T00:00:00.000Z" });
    assert.equal(server.last().body.occurred_at, "2026-01-01T00:00:00.000Z");
    await wiki.review("k1", 4, { eventId: "ev-auto-cache-1", occurredAt: "2026-02-02T00:00:00.000Z" });
    assert.equal(server.last().body.occurred_at, "2026-02-02T00:00:00.000Z");
  } finally {
    await server.close();
  }
});

test("exposed/opened/applied send memory.access with fixed action and no absent fields", async () => {
  const server = await fakeServer(200, {
    result: { inserted: 1, duplicate: 0, ignored_unrendered: 0, operation_id: "op-1" },
  });
  try {
    const wiki = new GSWiki("h", { url: server.url, token: "tk", sessionId: "s1", agentId: "a1" });
    for (const action of ["exposed", "opened", "applied"] as const) {
      const result = await wiki[action]({
        operation_id: "op-1",
        knowledge_ids: ["k1"],
        action: "forged",
      });
      assert.deepEqual(result, { inserted: 1, duplicate: 0, ignored_unrendered: 0, operation_id: "op-1" });
      const body = server.last().body;
      assert.equal(body.event, "memory.access");
      assert.deepEqual(body.payload, {
        operation_id: "op-1",
        knowledge_ids: ["k1"],
        action,
      });
      assert.equal(body.session_id, "s1");
    }
  } finally {
    await server.close();
  }
});
