import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { createHash } from "node:crypto";
import { __testing } from "../host.js";

const { textOf, mergeConfig, isSubagent, describeError, loadAllowlist } = __testing;

async function withBridge({ mode = "active", config = {}, respond, fetchHook } = {}, run) {
  const { apply } = await import("../host.js");
  const dir = mkdtempSync(path.join(tmpdir(), "gswiki-controls-"));
  const logFile = path.join(dir, "bridge.jsonl");
  const calls = [];
  const handlers = new Map();
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    const body = JSON.parse(init.body);
    calls.push({ url, body });
    const hooked = await fetchHook?.(url, init, body);
    if (hooked) return hooked;
    if (body.event === "memory.access") {
      return {
        ok: true,
        json: async () => ({
          result: { inserted: body.payload.knowledge_ids?.length ?? 0, duplicate: 0, ignored_unrendered: 0 },
        }),
      };
    }
    const result = respond?.(calls.length, body) ?? {
      should_inject: true,
      injection: "测试正文",
      hits: [],
      due: [],
    };
    return { ok: true, json: async () => ({ result }) };
  };
  const ctx = { on: (event, fn) => handlers.set(event, fn) };
  const agent = { id: "a-controls", session: { header: { id: "s-controls" } } };
  const messages = [{ role: "user", content: "请检索会话记忆控制" }];
  try {
    apply(ctx, {
      ...config,
      mode,
      logFile,
      inject: { scope: "corpus", ...(config.inject ?? {}) },
    });
    const preStep = handlers.get("agent/pre-step");
    assert.ok(preStep, "pre-step handler must be registered");
    const runTurn = (turn, overrides = {}) => {
      const turnMessages = overrides.messages ?? messages;
      const downstream = { kind: "enter", messages: turnMessages };
      return preStep(
        {
          agent: overrides.agent ?? agent,
          messages: turnMessages,
          turn,
          step: 1,
        },
        async () => downstream,
      );
    };
    const readLogs = () =>
      readFileSync(logFile, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line));
    await run({ calls, runTurn, readLogs, agent, messages });
  } finally {
    globalThis.fetch = originalFetch;
    rmSync(dir, { recursive: true, force: true });
  }
}

test("textOf collects the latest user text blocks", () => {
  const messages = [
    { role: "user", content: [{ type: "text", text: "第一问" }] },
    { role: "assistant", content: [{ type: "text", text: "回答" }] },
    { role: "user", content: "[提示] 第二问，需要历史偏好" },
  ];
  assert.equal(textOf(messages), "[提示] 第二问，需要历史偏好");
  assert.ok(!textOf(messages).includes("第一问"), "the previous user topic must not leak into recall");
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
  assert.equal(config.inject.sessionMaxChars, 3600);
  assert.equal(config.inject.cooldownTurns, 1);
  assert.equal(config.inject.minPromptChars, 8, "short commands are skipped by default");
  assert.equal(
    mergeConfig({ inject: { minPromptChars: 2 } }).inject.minPromptChars,
    2,
    "the request gate remains configurable; the server stays the main defence",
  );
});

test("mergeConfig accepts only non-negative integer session controls", () => {
  assert.equal(mergeConfig({ inject: { sessionMaxChars: 0 } }).inject.sessionMaxChars, 0);
  assert.equal(mergeConfig({ inject: { cooldownTurns: 0 } }).inject.cooldownTurns, 0);
  for (const value of [-1, 1.5, "10", null, Number.POSITIVE_INFINITY]) {
    assert.equal(
      mergeConfig({ inject: { sessionMaxChars: value } }).inject.sessionMaxChars,
      3600,
      `invalid sessionMaxChars must use the safe default: ${String(value)}`,
    );
    assert.equal(
      mergeConfig({ inject: { cooldownTurns: value } }).inject.cooldownTurns,
      1,
      `invalid cooldownTurns must use the safe default: ${String(value)}`,
    );
  }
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
      inject: { scope: "corpus", minPromptChars: 2 },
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

test("a short latest command does not recall the previous user topic", async () => {
  const { apply } = await import("../host.js");
  const calls = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url, body: JSON.parse(init.body) });
    return {
      ok: true,
      json: async () => ({ result: { should_inject: false, injection: "", hits: [], due: [] } }),
    };
  };
  const handlers = new Map();
  const ctx = { on: (event, fn) => handlers.set(event, fn) };
  try {
    apply(ctx, {
      mode: "active",
      logFile: "/tmp/gswiki-bridge-short-test.jsonl",
      inject: { scope: "corpus" },
    });
    const preStep = handlers.get("agent/pre-step");
    const messages = [
      { role: "user", content: "退款流程 先确认原因" },
      { role: "assistant", content: "上一轮回答" },
      { role: "user", content: "完成 P4" },
    ];
    const downstream = { kind: "enter", messages };
    const result = await preStep(
      { agent: { id: "a1", session: { header: { id: "s-short" } } }, messages, turn: 1, step: 1 },
      async () => downstream,
    );
    assert.equal(calls.length, 0, "the bridge must not spend a request on a short command");
    assert.deepEqual(result.messages, messages, "no old-topic context may be appended");
  } finally {
    globalThis.fetch = originalFetch;
    rmSync("/tmp/gswiki-bridge-short-test.jsonl", { force: true });
  }
});

test("standalone letter-digit identifiers bypass only the bridge length gate", async () => {
  const { apply } = await import("../host.js");
  const calls = [];
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url, body: JSON.parse(init.body) });
    return {
      ok: true,
      json: async () => ({ result: { should_inject: false, injection: "", hits: [], due: [] } }),
    };
  };
  const handlers = new Map();
  const ctx = { on: (event, fn) => handlers.set(event, fn) };
  try {
    apply(ctx, {
      mode: "active",
      logFile: "/tmp/gswiki-bridge-identifier-test.jsonl",
      inject: { scope: "corpus" },
    });
    const preStep = handlers.get("agent/pre-step");
    let turn = 0;
    const run = (content) => {
      const downstream = { kind: "enter", messages: [{ role: "user", content }] };
      turn += 1;
      return preStep(
        { agent: { id: "a1", session: { header: { id: "s-id" } } }, messages: downstream.messages, turn, step: 1 },
        async () => downstream,
      );
    };
    await run("P4");
    await run("abc123");
    assert.deepEqual(
      calls.map((call) => call.body.payload.prompt),
      ["P4", "abc123"],
      "the rule is generic, not a P4 special case",
    );
    await run("完成P4");
    await run("完成 P4");
    assert.equal(calls.length, 2, "short commands still stay below the default bridge gate");
  } finally {
    globalThis.fetch = originalFetch;
    rmSync("/tmp/gswiki-bridge-identifier-test.jsonl", { force: true });
  }
});

test("recently injected ids are excluded on the next turn", async () => {
  // 防重复疲劳：同一 query 命中同一批记忆时，下一 eligible turn 必须把已注入的 id 排除。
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
    await preStep(...args(3));
    assert.deepEqual(
      calls[1].body.payload.exclude,
      ["kno_a", "kno_b"],
      "the next eligible turn must exclude the ids injected on turn one",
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

test("session budget limits max_chars and skips retrieval when exhausted", async () => {
  await withBridge(
    {
      config: { inject: { sessionMaxChars: 6, cooldownTurns: 0 } },
      respond: (call) => ({
        should_inject: true,
        injection: call === 1 ? "1234" : "56",
        hits: [],
        due: [],
      }),
    },
    async ({ calls, runTurn, readLogs }) => {
      await runTurn(1);
      await runTurn(2);
      assert.equal(calls[0].body.payload.max_chars, 6);
      assert.equal(calls[1].body.payload.max_chars, 2, "only the remaining budget is requested");
      const skipped = await runTurn(3);
      assert.equal(calls.length, 2, "an exhausted session must skip retrieval");
      assert.equal(skipped.messages.length, 1, "a skipped turn remains unchanged");
      const skip = readLogs().findLast((record) => record.ev === "inject-skip");
      assert.equal(skip.reason, "budget_exhausted");
      assert.equal(skip.sessionChars, 6);
      assert.equal(skip.remaining, 0);
    },
  );
});

test("zero session budget skips before the first retrieval", async () => {
  await withBridge(
    { config: { inject: { sessionMaxChars: 0 } } },
    async ({ calls, runTurn, readLogs }) => {
      const result = await runTurn(1);
      assert.equal(calls.length, 0);
      assert.equal(result.messages.length, 1);
      const skip = readLogs().find((record) => record.ev === "inject-skip");
      assert.equal(skip.reason, "budget_exhausted");
      assert.equal(skip.mode, "active");
      assert.equal(skip.sessionChars, 0);
      assert.equal(skip.remaining, 0);
    },
  );
});

test("shadow budget skip logs carry the configured mode", async () => {
  await withBridge(
    { mode: "shadow", config: { inject: { sessionMaxChars: 0 } } },
    async ({ runTurn, readLogs }) => {
      await runTurn(1);
      const skip = readLogs().find((record) => record.ev === "inject-skip");
      assert.equal(skip.reason, "budget_exhausted");
      assert.equal(skip.mode, "shadow");
    },
  );
});

test("shadow inject-miss logs carry the configured mode", async () => {
  await withBridge(
    {
      mode: "shadow",
      respond: () => ({ should_inject: false, injection: "", hits: [], due: [] }),
    },
    async ({ runTurn, readLogs }) => {
      await runTurn(1);
      const miss = readLogs().find((record) => record.ev === "inject-miss");
      assert.equal(miss.mode, "shadow");
    },
  );
});

test("cooldown one leaves one complete turn between injections", async () => {
  await withBridge(
    { config: { inject: { sessionMaxChars: 100 } } },
    async ({ calls, runTurn, readLogs }) => {
      await runTurn(1);
      await runTurn(2);
      assert.equal(calls.length, 1, "the immediately following turn is a full cooldown turn");
      let skip = readLogs().findLast((record) => record.ev === "inject-skip");
      assert.equal(skip.reason, "cooldown");
      await runTurn(3);
      assert.equal(calls.length, 2, "injection resumes after one complete cooldown turn");
      await runTurn(4);
      assert.equal(calls.length, 2, "each new injection starts another cooldown");
      skip = readLogs().findLast((record) => record.ev === "inject-skip");
      assert.equal(skip.reason, "cooldown");
    },
  );
});

test("active and shadow keep recent ids and budgets isolated", async () => {
  await withBridge(
    {
      mode: "active",
      config: { inject: { sessionMaxChars: 10, cooldownTurns: 0 } },
      respond: () => ({
        should_inject: true,
        injection: "abc",
        hits: [{ knowledge_id: "kno_active" }],
        due: [],
      }),
    },
    async (active) => {
      const activeFirst = await active.runTurn(1);
      assert.equal(activeFirst.messages.length, 2);
      await withBridge(
        {
          mode: "shadow",
          config: { inject: { sessionMaxChars: 10, cooldownTurns: 0 } },
          respond: () => ({
            should_inject: true,
            injection: "12345",
            hits: [{ knowledge_id: "kno_shadow" }],
            due: [],
          }),
        },
        async (shadow) => {
          await shadow.runTurn(1);
          const shadowSecond = await shadow.runTurn(2);
          assert.equal(shadowSecond.messages.length, 1, "shadow never appends to messages");
          assert.deepEqual(shadow.calls[1].body.payload.exclude, ["kno_shadow"]);
          assert.equal(shadow.calls[1].body.payload.max_chars, 5);
          const shadowLog = shadow.readLogs().findLast((record) => record.ev === "shadow");
          assert.equal(shadowLog.sessionChars, 10);
          assert.equal(shadowLog.remaining, 0);
        },
      );
      await active.runTurn(2);
      assert.deepEqual(
        active.calls[1].body.payload.exclude,
        ["kno_active"],
        "shadow hits must not enter the active exclusion window",
      );
      assert.equal(
        active.calls[1].body.payload.max_chars,
        7,
        "shadow injection must not consume the active budget",
      );
      const activeLog = active.readLogs().findLast((record) => record.ev === "inject");
      assert.equal(activeLog.sessionChars, 6);
      assert.equal(activeLog.remaining, 4);
    },
  );
});

test("rendered_ids excludes only fully rendered hits", async () => {
  await withBridge(
    {
      config: { inject: { cooldownTurns: 0 } },
      respond: () => ({
        should_inject: true,
        injection: "仅完整渲染首尾两项",
        hits: [
          { knowledge_id: "kno_rendered_a" },
          { knowledge_id: "kno_truncated" },
          { knowledge_id: "kno_rendered_b" },
        ],
        rendered_ids: ["kno_rendered_a", "kno_rendered_b"],
        due: [],
      }),
    },
    async ({ calls, runTurn, readLogs }) => {
      await runTurn(1);
      await runTurn(2);
      assert.deepEqual(calls[1].body.payload.exclude, ["kno_rendered_a", "kno_rendered_b"]);
      assert.ok(!calls[1].body.payload.exclude.includes("kno_truncated"));
      const injected = readLogs().findLast((record) => record.ev === "inject");
      assert.equal(injected.renderedIdsSource, "rendered_ids");
      assert.equal(injected.excludeCount, 2);
      assert.ok(!JSON.stringify(injected).includes("kno_truncated"));
    },
  );
});

test("legacy responses fall back to hit ids and mark the log source", async () => {
  await withBridge(
    {
      config: { inject: { cooldownTurns: 0 } },
      respond: () => ({
        should_inject: true,
        injection: "旧服务正文",
        hits: [{ knowledge_id: "kno_legacy_a" }, { knowledge_id: "kno_legacy_b" }],
        due: [],
      }),
    },
    async ({ calls, runTurn, readLogs }) => {
      await runTurn(1);
      await runTurn(2);
      assert.deepEqual(calls[1].body.payload.exclude, ["kno_legacy_a", "kno_legacy_b"]);
      const injected = readLogs().findLast((record) => record.ev === "inject");
      assert.equal(injected.renderedIdsSource, "legacy_hits");
    },
  );
});

for (const scenario of [
  {
    name: "rendered_ids",
    response: {
      hits: [{ knowledge_id: "kno_rendered" }, { knowledge_id: "kno_not_rendered" }],
      rendered_ids: ["kno_rendered"],
    },
  },
  {
    name: "legacy hits",
    response: { hits: [{ knowledge_id: "kno_legacy" }] },
  },
]) {
  test(`oversized ${scenario.name} response is rejected without consuming state`, async () => {
    await withBridge(
      {
        config: { inject: { sessionMaxChars: 2 } },
        respond: () => ({
          should_inject: true,
          injection: "😀😀😀",
          ...scenario.response,
          due: [],
        }),
      },
      async ({ calls, runTurn, readLogs }) => {
        const first = await runTurn(1);
        assert.equal(first.messages.length, 1, "an oversized response must not be appended");
        const second = await runTurn(2);
        assert.equal(second.messages.length, 1, "the oversized body is never truncated or appended");
        assert.equal(calls.length, 2, "a rejected response must not consume cooldown state");
        assert.equal(calls[1].body.payload.max_chars, 2, "the session budget remains untouched");
        assert.equal(calls[1].body.payload.exclude, undefined, "no response id enters recent state");
        const logs = readLogs();
        const skips = logs.filter((record) => record.ev === "inject-skip");
        assert.equal(skips.length, 2);
        for (const skip of skips) {
          assert.equal(skip.reason, "response_over_budget");
          assert.equal(skip.mode, "active");
          assert.equal(skip.sessionChars, 0);
          assert.equal(skip.remaining, 2);
          assert.equal(skip.excludeCount, 0);
        }
        assert.ok(!logs.some((record) => record.ev === "inject"));
      },
    );
  });
}

test("injection logs contain stable hashes and Unicode metrics without content", async () => {
  const injection = "正文-secret-😀";
  await withBridge(
    {
      respond: () => ({
        should_inject: true,
        injection,
        hits: [{ knowledge_id: "kno_never_log", title: "秘密标题" }],
        due: [],
      }),
    },
    async ({ runTurn, readLogs }) => {
      await runTurn(1);
      const record = readLogs().find((item) => item.ev === "inject");
      const codePoints = [...injection].length;
      assert.equal(record.contentHash, createHash("sha256").update(injection, "utf8").digest("hex"));
      assert.equal(record.utf8Bytes, Buffer.byteLength(injection, "utf8"));
      assert.equal(record.codePoints, codePoints);
      assert.equal(record.chars, injection.length, "the legacy UTF-16 length field remains");
      assert.equal(record.excludeCount, 0);
      assert.equal(record.sessionChars, codePoints);
      assert.equal(record.remaining, 3600 - codePoints);
      const serialized = JSON.stringify(record);
      assert.ok(!serialized.includes(injection));
      assert.ok(!serialized.includes("秘密标题"));
      assert.ok(!serialized.includes("kno_never_log"));
    },
  );
});

test("identical injection text produces the same content hash", async () => {
  await withBridge(
    { config: { inject: { cooldownTurns: 0 } } },
    async ({ runTurn, readLogs }) => {
      await runTurn(1);
      await runTurn(2);
      const records = readLogs().filter((record) => record.ev === "inject");
      assert.equal(records.length, 2);
      assert.match(records[0].contentHash, /^[0-9a-f]{64}$/);
      assert.equal(records[0].contentHash, records[1].contentHash);
    },
  );
});

test("active injection preserves the prefix and appends one fresh UUID user message", async () => {
  await withBridge(
    { config: { inject: { cooldownTurns: 0 } } },
    async ({ runTurn }) => {
      const history = [
        { role: "system", content: "固定系统提示" },
        { role: "user", content: "请检索会话记忆控制" },
      ];
      const snapshot = structuredClone(history);
      const first = await runTurn(1, { messages: history });
      const second = await runTurn(2, { messages: history });
      assert.deepEqual(history, snapshot, "the original history is not mutated");
      for (const result of [first, second]) {
        assert.equal(result.messages.length, history.length + 1);
        for (let index = 0; index < history.length; index += 1) {
          assert.strictEqual(result.messages[index], history[index]);
        }
        const appended = result.messages.at(-1);
        assert.match(
          appended.id,
          /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
        );
        assert.equal(appended.role, "user");
        assert.deepEqual(appended.content, [{ type: "text", text: "测试正文" }]);
        assert.deepEqual(appended.source, { kind: "gswiki-memory" });
      }
      assert.notEqual(first.messages.at(-1).id, second.messages.at(-1).id);
    },
  );
});

const exposureBaseResult = {
  should_inject: true,
  injection: "权威渲染正文-secret",
  hits: [
    { knowledge_id: "kno_r1", title: "秘密标题1" },
    { knowledge_id: "kno_tail", title: "未渲染标题" },
    { knowledge_id: "kno_r2", title: "秘密标题2" },
  ],
  rendered_ids: ["kno_r1", "kno_r2"],
  due: [{ knowledge_id: "kno_due" }],
  operation_id: "op-1",
  decision_id: "dec-1",
  rank_state_epoch: 7,
};

const exposureCalls = (calls) =>
  calls.filter((call) => call.body.event === "memory.access");
const contextCalls = (calls) =>
  calls.filter((call) => call.body.event === "context.request");

test("active exposure fires once with only authoritative rendered ids and clean logs", async () => {
  await withBridge(
    { respond: () => exposureBaseResult },
    async ({ calls, runTurn, readLogs }) => {
      const result = await runTurn(1);
      assert.equal(result.messages.length, 2);
      const exposures = exposureCalls(calls);
      assert.equal(exposures.length, 1);
      const { payload } = exposures[0].body;
      assert.equal(payload.action, "exposed");
      assert.equal(payload.operation_id, "op-1");
      assert.equal(payload.decision_id, "dec-1");
      assert.equal(payload.rank_state_epoch, 7);
      assert.deepEqual(payload.knowledge_ids, ["kno_r1", "kno_r2"]);
      assert.equal(payload.memory_scope, undefined);
      assert.equal(payload.occurred_at, undefined);
      assert.equal(contextCalls(calls)[0].body.payload.memory_scope, undefined);

      const logs = readLogs();
      const recorded = logs.find((record) => record.ev === "exposure-recorded");
      assert.ok(recorded);
      assert.equal(recorded.mode, "active");
      assert.equal(recorded.operationId, "op-1");
      assert.equal(recorded.count, 2);
      assert.ok(!logs.some((record) => record.ev === "exposure-error"));
      const exposureLogs = JSON.stringify(recorded);
      assert.ok(!exposureLogs.includes("kno_r1"));
      assert.ok(!exposureLogs.includes("kno_r2"));
    },
  );
});

test("shadow, over-budget, empty rendered_ids, legacy and miss send no exposure", async () => {
  await withBridge({ mode: "shadow", respond: () => exposureBaseResult }, async ({ calls, runTurn }) => {
    await runTurn(1);
    assert.equal(exposureCalls(calls).length, 0);
  });
  await withBridge(
    { config: { inject: { sessionMaxChars: 2 } }, respond: () => exposureBaseResult },
    async ({ calls, runTurn }) => {
      await runTurn(1);
      assert.equal(exposureCalls(calls).length, 0);
    },
  );
  await withBridge(
    { respond: () => ({ ...exposureBaseResult, rendered_ids: [] }) },
    async ({ calls, runTurn }) => {
      const result = await runTurn(1);
      assert.equal(result.messages.length, 2);
      assert.equal(exposureCalls(calls).length, 0);
    },
  );
  await withBridge(
    {
      config: { inject: { cooldownTurns: 0 } },
      respond: () => {
        const legacy = { ...exposureBaseResult };
        delete legacy.rendered_ids;
        return legacy;
      },
    },
    async ({ calls, runTurn }) => {
      await runTurn(1);
      assert.equal(exposureCalls(calls).length, 0);
      await runTurn(2);
      assert.deepEqual(contextCalls(calls)[1].body.payload.exclude, [
        "kno_r1",
        "kno_tail",
        "kno_r2",
      ]);
    },
  );
  await withBridge(
    { respond: () => ({ should_inject: false, injection: "", rendered_ids: ["kno_r1"], operation_id: "op-1", decision_id: "dec-1" }) },
    async ({ calls, runTurn }) => {
      await runTurn(1);
      assert.equal(exposureCalls(calls).length, 0);
    },
  );
});

test("missing or empty operation_id / decision_id suppresses exposure", async () => {
  for (const patch of [
    { operation_id: undefined },
    { operation_id: "" },
    { decision_id: undefined },
    { decision_id: "" },
  ]) {
    await withBridge(
      { respond: () => ({ ...exposureBaseResult, ...patch }) },
      async ({ calls, runTurn }) => {
        const result = await runTurn(1);
        assert.equal(result.messages.length, 2);
        assert.equal(exposureCalls(calls).length, 0);
      },
    );
  }
});

test("memoryScope defaults to null, validates input, and is never derived from session", async () => {
  assert.equal(mergeConfig({}).inject.memoryScope, null);
  for (const bad of ["session", 42, { scope_type: " ", scope_id: "x" }, { scope_type: "user" }, { scope_id: "u1" }, { scope_type: "user", scope_id: 1 }]) {
    assert.equal(mergeConfig({ inject: { memoryScope: bad } }).inject.memoryScope, null);
  }
  const explicit = { scope_type: "agent", scope_id: "agent-7" };
  assert.deepEqual(mergeConfig({ inject: { memoryScope: explicit } }).inject.memoryScope, explicit);

  await withBridge(
    { config: { inject: { memoryScope: explicit } }, respond: () => exposureBaseResult },
    async ({ calls, runTurn }) => {
      await runTurn(1);
      assert.deepEqual(contextCalls(calls)[0].body.payload.memory_scope, explicit);
      assert.deepEqual(exposureCalls(calls)[0].body.payload.memory_scope, explicit);
    },
  );
  await withBridge(
    { config: { inject: { memoryScope: "harness" } }, respond: () => exposureBaseResult },
    async ({ calls, runTurn, readLogs }) => {
      const result = await runTurn(1);
      assert.equal(result.messages.length, 1, "invalid narrow scope must fail closed, not inject legacy");
      assert.equal(contextCalls(calls).length, 0);
      assert.equal(exposureCalls(calls).length, 0);
      assert.ok(readLogs().some((record) => record.ev === "inject-blocked" && record.reason === "invalid_memory_scope"));
    },
  );
});

test("exposure response must confirm persisted or duplicate rows", async () => {
  for (const badResult of [{}, { inserted: 0, duplicate: 0, ignored_unrendered: 2 }]) {
    await withBridge(
      {
        respond: () => exposureBaseResult,
        fetchHook: async (url, init, body) =>
          body.event === "memory.access"
            ? { ok: true, json: async () => ({ result: badResult }) }
            : null,
      },
      async ({ runTurn, readLogs }) => {
        const result = await runTurn(1);
        assert.equal(result.messages.length, 2, "feedback failure keeps the appended context");
        const logs = readLogs();
        assert.ok(logs.some((record) => record.ev === "exposure-error"));
        assert.ok(!logs.some((record) => record.ev === "exposure-recorded"));
      },
    );
  }
  await withBridge(
    {
      respond: () => exposureBaseResult,
      fetchHook: async (url, init, body) =>
        body.event === "memory.access"
          ? { ok: true, json: async () => ({ result: { inserted: 0, duplicate: 2 } }) }
          : null,
    },
    async ({ runTurn, readLogs }) => {
      await runTurn(1);
      assert.ok(readLogs().some((record) => record.ev === "exposure-recorded"));
    },
  );
});

test("exposure failure still returns appended messages, consumes budget and logs exposure-error", async () => {
  for (const failureMode of ["reject", "http-error"]) {
    await withBridge(
      {
        config: { inject: { cooldownTurns: 0 } },
        respond: () => exposureBaseResult,
        fetchHook: async (url, init, body) => {
          if (body.event === "memory.access") {
            if (failureMode === "reject") throw new Error("network down 正文-secret");
            return { ok: false, status: 500, text: async () => "server exploded 秘密标题" };
          }
          return null;
        },
      },
      async ({ calls, runTurn, readLogs }) => {
        const first = await runTurn(1);
        assert.equal(first.messages.length, 2);
        assert.equal(first.messages.at(-1).content[0].text, "权威渲染正文-secret");
        const second = await runTurn(2);
        assert.equal(second.messages.length, 2);
        assert.deepEqual(contextCalls(calls)[1].body.payload.exclude, ["kno_r1", "kno_r2"]);
        const logs = readLogs();
        assert.ok(logs.some((record) => record.ev === "exposure-error" && record.mode === "active"));
        assert.ok(!logs.some((record) => record.ev === "exposure-recorded"));
        for (const record of logs.filter((item) => item.ev === "exposure-error")) {
          const text = JSON.stringify(record);
          assert.ok(!text.includes("权威渲染正文"));
          assert.ok(!text.includes("秘密标题"));
          assert.ok(!text.includes("kno_r1"));
        }
      },
    );
  }
});

test("failed active exposure is retried before the next injection and dequeued once", async () => {
  let contextIndex = 0;
  let exposureAttempt = 0;
  await withBridge(
    {
      config: { inject: { cooldownTurns: 0, memoryScope: { scope_type: "user", scope_id: "u-1" } } },
      respond: () => {
        contextIndex += 1;
        return {
          ...exposureBaseResult,
          operation_id: `op-retry-${contextIndex}`,
          decision_id: `dec-retry-${contextIndex}`,
        };
      },
      fetchHook: async (url, init, body) => {
        if (body.event !== "memory.access") return null;
        exposureAttempt += 1;
        if (exposureAttempt === 1) {
          return { ok: false, status: 500, text: async () => "temporary failure" };
        }
        return {
          ok: true,
          json: async () => ({
            result: { inserted: body.payload.knowledge_ids.length, duplicate: 0 },
          }),
        };
      },
    },
    async ({ calls, runTurn, readLogs }) => {
      const first = await runTurn(1);
      assert.equal(first.messages.length, 2, "first injection still returns despite exposure 500");
      assert.equal(exposureCalls(calls).length, 1);

      const second = await runTurn(2);
      assert.equal(second.messages.length, 2);
      const afterSecond = exposureCalls(calls);
      const firstOpCalls = afterSecond.filter(
        (call) => call.body.payload.operation_id === "op-retry-1",
      );
      assert.equal(firstOpCalls.length, 2, "failed operation is retried once on the next pre-step");
      assert.deepEqual(firstOpCalls[1].body.payload, firstOpCalls[0].body.payload);
      assert.deepEqual(firstOpCalls[1].body.payload.knowledge_ids, ["kno_r1", "kno_r2"]);
      assert.ok(
        calls.indexOf(firstOpCalls[1]) < calls.indexOf(contextCalls(calls)[1]),
        "pending exposure flushes before the next context.request",
      );

      await runTurn(3);
      const allFirstOpCalls = exposureCalls(calls).filter(
        (call) => call.body.payload.operation_id === "op-retry-1",
      );
      assert.equal(allFirstOpCalls.length, 2, "dequeued operation is not reported again");
      assert.ok(readLogs().some((record) => record.ev === "exposure-recorded"));
    },
  );
});

test("sceneRecall true opts into scene_recall and appends injections without operation_id", async () => {
  await withBridge(
    {
      mode: "active",
      config: { inject: { sceneRecall: true } },
      respond: () => ({
        should_inject: true,
        injection: "[GS Wiki 记忆] 场景规则",
        hits: [{ knowledge_id: "kno_scene_hit", summary: "场景规则" }],
        due: [],
        rendered_ids: ["kno_scene_hit"],
        data: { scene_recall: { route: "proceed_fast", scene: "coding_edit" } },
      }),
    },
    async ({ calls, runTurn, readLogs }) => {
      const result = await runTurn(1);
      const ctxReq = calls.find((c) => c.body.event === "context.request");
      assert.ok(ctxReq, "context.request sent");
      assert.equal(ctxReq.body.payload.scene_recall, true, "bridge opts in with scene_recall=true");
      assert.equal(result.messages.length, 2, "scene injection text appended even without operation_id");
      const lastText = result.messages[result.messages.length - 1].content?.[0]?.text ?? "";
      assert.ok(lastText.includes("场景规则"));
      assert.equal(
        calls.filter((c) => c.body.event === "memory.access").length,
        0,
        "no fake exposure event emitted when operation_id is null",
      );
      const loaded = readLogs().find((l) => l.ev === "loaded");
      assert.equal(loaded.sceneRecall, true, "loaded log records sceneRecall=true");
    },
  );
});

test("sceneRecall true abstains without appending messages when server declines injection", async () => {
  await withBridge(
    {
      mode: "active",
      config: { inject: { sceneRecall: true } },
      respond: () => ({
        should_inject: false,
        injection: "",
        hits: [{ knowledge_id: "kno_ptr" }],
        due: [],
        rendered_ids: [],
        data: { scene_recall: { route: "abstain_to_slow", scene: "trading_exec" } },
      }),
    },
    async ({ runTurn, readLogs }) => {
      const result = await runTurn(1);
      assert.equal(result.messages.length, 1, "messages untouched on scene abstention");
      const miss = readLogs().find((l) => l.ev === "inject-miss");
      assert.ok(miss, "inject-miss logged");
      assert.equal(miss.scene, "trading_exec");
      assert.equal(miss.route, "abstain_to_slow");
    },
  );
});
