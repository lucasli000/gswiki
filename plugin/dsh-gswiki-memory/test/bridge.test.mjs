import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { __testing } from "../host.js";

const { textOf, mergeConfig, isSubagent, describeError, loadAllowlist } = __testing;

test("textOf collects the latest user text blocks", () => {
  const messages = [
    { role: "user", content: [{ type: "text", text: "第一问" }] },
    { role: "assistant", content: [{ type: "text", text: "回答" }] },
    { role: "user", content: "[提示] 第二问，需要历史偏好" },
  ];
  assert.match(textOf(messages), /第二问/);
  assert.ok(!textOf(messages).includes("回答"));
});

test("textOf handles an empty or malformed message list", () => {
  assert.equal(textOf(undefined), "");
  assert.equal(textOf([]), "");
  assert.equal(textOf([{ role: "assistant", content: "只有一条回答" }]), "");
});

test("mergeConfig validates mode", () => {
  assert.equal(mergeConfig({ mode: "bogus" }).mode, "shadow");
  assert.equal(mergeConfig({ mode: "active" }).mode, "active");
  assert.equal(mergeConfig({}).mode, "shadow");
});

test("mergeConfig keeps nested section defaults", () => {
  const config = mergeConfig({ inject: { maxChars: 500 } });
  assert.equal(config.inject.maxChars, 500);
  assert.equal(config.inject.memoryLimit, 3, "unset sibling fields keep their default");
  assert.equal(config.inject.scope, "allowlist", "the injection scope defaults to allowlist");
});

test("isSubagent reads the session header origin DSH documents", () => {
  // dsh-session/src/types.ts: `parentSession` presence does not classify a Session
  // as a subagent; `origin` does. Id shape is not a signal either.
  assert.equal(isSubagent({ session: { header: { id: "session-abc" } } }), false);
  assert.equal(isSubagent({}), false, "an agent with no session is not a subagent");
  assert.equal(isSubagent(undefined), false);
  assert.equal(
    isSubagent({
      session: { header: { id: "1f0e3dad-0000-4000-8000-000000000000", origin: "subagent" } },
    }),
    true,
  );
  // A side conversation and a rewind child are ordinary sessions, not subagents.
  assert.equal(
    isSubagent({ session: { header: { id: "s1", origin: "side" } } }),
    false,
  );
  assert.equal(
    isSubagent({ session: { header: { id: "s2", origin: "rewind" } } }),
    false,
  );
});

test("describeError renders every error shape into one line", () => {
  assert.equal(describeError(null), "unknown error");
  assert.equal(describeError("boom"), "boom");
  assert.equal(describeError(new Error("boom")), "boom");
  assert.equal(describeError({ message: "boom" }), "boom");
  assert.ok(describeError({ nested: { deep: true } }).includes("nested"));
});

test("the default allowlist fails closed without explicit configuration", () => {
  const { ids, source } = loadAllowlist(mergeConfig({}));
  assert.equal(ids, null);
  assert.equal(source, "unavailable: no allowlist configured");
});

test("a missing allowlist fails closed instead of widening to the corpus", () => {
  const missing = loadAllowlist(
    mergeConfig({ inject: { allowlistFile: "/nonexistent/ids.json" } }),
  );
  assert.equal(missing.ids, null, "an unreadable allowlist must block injection");
  assert.match(missing.source, /unavailable/);
});

test("an explicit config allowlist is used verbatim", () => {
  const config = mergeConfig({ inject: { allowlist: ["kno_a", "kno_b", null] } });
  const { ids, source } = loadAllowlist(config);
  assert.equal(source, "config");
  assert.deepEqual([...ids].sort(), ["kno_a", "kno_b"]);
});

test("corpus scope opts out of the allowlist entirely", () => {
  const { ids, source } = loadAllowlist(mergeConfig({ inject: { scope: "corpus" } }));
  assert.equal(ids, null);
  assert.equal(source, "corpus");
});

test("an empty allowlist file blocks injection", () => {
  const dir = mkdtempSync(path.join(tmpdir(), "gswiki-bridge-"));
  try {
    const file = path.join(dir, "ids.json");
    writeFileSync(file, "[]");
    const { ids } = loadAllowlist(mergeConfig({ inject: { allowlistFile: file } }));
    assert.ok(ids);
    assert.equal(ids.size, 0, "an empty set is not permission to inject");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("corpus scope reaches the server without an allowlist field", async () => {
  // 回归：corpus 模式曾把 loadAllowlist 的 null 误当 fail-closed，永远走不到服务端。
  const { apply } = await import("../host.js");
  const calls = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url, body: JSON.parse(init.body) });
    return {
      ok: true,
      json: async () => ({
        result: { should_inject: true, injection: "[GS Wiki 记忆 · 精准注入]\n- 条目", hits: [{}], due: [] },
      }),
    };
  };
  const handlers = new Map();
  const ctx = { on: (event, fn) => handlers.set(event, fn) };
  try {
    apply(ctx, {
      mode: "active",
      logFile: "/tmp/gswiki-bridge-test.jsonl",
      inject: { scope: "corpus" },
    });
    const preStep = handlers.get("agent/pre-step");
    assert.ok(preStep, "pre-step handler must be registered");
    const downstream = {
      kind: "enter",
      messages: [{ role: "user", content: [{ type: "text", text: "排查注入问题" }] }],
    };
    const result = await preStep(
      { agent: { id: "a1", session: { header: { id: "s1" } } }, messages: downstream.messages, turn: 1, step: 1 },
      async () => downstream,
    );
    assert.equal(calls.length, 1, "corpus scope must reach the server");
    assert.equal(calls[0].body.payload.allowlist, undefined, "no allowlist constraint in corpus mode");
    assert.equal(result.messages.length, 2, "injection appended to the turn");
  } finally {
    globalThis.fetch = originalFetch;
    rmSync("/tmp/gswiki-bridge-test.jsonl", { force: true });
  }
});

test("recently injected ids are excluded on the next turn", async () => {
  // 防重复疲劳：同一 query 命中同一批记忆时，下一轮必须把已注入的 id 排除。
  const { apply } = await import("../host.js");
  const calls = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url, body: JSON.parse(init.body) });
    return {
      ok: true,
      json: async () => ({
        result: {
          should_inject: true,
          injection: "[GS Wiki 记忆 · 精准注入]\n- 条目",
          hits: [{ knowledge_id: "kno_a" }, { knowledge_id: "kno_b" }],
          due: [],
        },
      }),
    };
  };
  const handlers = new Map();
  const ctx = { on: (event, fn) => handlers.set(event, fn) };
  try {
    apply(ctx, {
      mode: "active",
      logFile: "/tmp/gswiki-bridge-test.jsonl",
      inject: { scope: "corpus" },
    });
    const preStep = handlers.get("agent/pre-step");
    const session = { header: { id: "sess-exclude" } };
    const downstream = {
      kind: "enter",
      messages: [{ role: "user", content: [{ type: "text", text: "同一个问题再问一次" }] }],
    };
    const args = (turn) => [
      { agent: { id: "a1", session }, messages: downstream.messages, turn, step: 1 },
      async () => downstream,
    ];
    await preStep(...args(1));
    assert.equal(calls[0].body.payload.exclude, undefined, "first turn has no history");
    await preStep(...args(2));
    assert.deepEqual(
      calls[1].body.payload.exclude,
      ["kno_a", "kno_b"],
      "second turn must exclude the ids injected on turn one",
    );
    // 另一个会话不受影响。
    const other = {
      kind: "enter",
      messages: [{ role: "user", content: [{ type: "text", text: "同一个问题再问一次" }] }],
    };
    await preStep(
      { agent: { id: "a2", session: { header: { id: "sess-other" } } }, messages: other.messages, turn: 1, step: 1 },
      async () => other,
    );
    assert.equal(calls[2].body.payload.exclude, undefined, "other sessions start clean");
  } finally {
    globalThis.fetch = originalFetch;
    rmSync("/tmp/gswiki-bridge-test.jsonl", { force: true });
  }
});
