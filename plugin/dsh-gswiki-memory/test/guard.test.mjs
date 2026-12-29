import { test } from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { apply, __testing } from "../host.js";

const { mergeConfig, sanitizeGuardArgsForCheck, DEFAULTS } = __testing;

async function startMockServer(handler) {
  const server = http.createServer((req, res) => {
    let raw = "";
    req.setEncoding("utf8");
    req.on("data", (chunk) => {
      raw += chunk;
    });
    req.on("end", () => {
      let body = {};
      try {
        body = raw ? JSON.parse(raw) : {};
      } catch {
        body = { __raw: raw };
      }
      handler({ req, res, body });
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  return {
    url: `http://127.0.0.1:${port}`,
    async close() {
      server.closeAllConnections?.();
      await new Promise((resolve) => server.close(resolve));
    },
  };
}

async function unusedClosedPortUrl() {
  const srv = await startMockServer((_ctx) => {});
  const url = srv.url;
  await srv.close();
  return url;
}

function makeCtx() {
  const handlers = new Map();
  return {
    handlers,
    ctx: {
      on: (event, fn) => {
        handlers.set(event, fn);
      },
    },
  };
}

function readJsonl(file) {
  try {
    return readFileSync(file, "utf8")
      .trim()
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line));
  } catch {
    return [];
  }
}

async function waitFor(predicate, timeoutMs = 1500) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 15));
  }
  throw new Error("waitFor timed out");
}

function noticeText(entry) {
  if (typeof entry === "string") return entry;
  if (Array.isArray(entry?.content)) {
    return entry.content.map((block) => block?.text ?? "").join("");
  }
  return JSON.stringify(entry ?? "");
}

async function runPreTool(ctx, handlers, exec, nextImpl) {
  const fn = handlers.get("tools/pre-execute");
  assert.ok(fn, "tools/pre-execute handler must be registered");
  const next = nextImpl ?? (async () => ({ kind: "next-ok" }));
  return fn(exec, next);
}

function withTempLog() {
  const dir = mkdtempSync(path.join(tmpdir(), "gswiki-guard-test-"));
  return { dir, logFile: path.join(dir, "bridge.jsonl"), cleanup: () => rmSync(dir, { recursive: true, force: true }) };
}

test("mergeConfig provides safe guard and trajectory defaults and merges overrides", () => {
  const cfg = mergeConfig({});
  assert.deepEqual(cfg.guard, {
    enabled: true,
    timeoutMs: 300,
    failOpenOnTimeout: true,
    hardRedlines: [],
  });
  assert.deepEqual(cfg.trajectory, {
    enabled: true,
    batchSize: 20,
    flushIntervalMs: 30000,
    maxQueue: 500,
  });
  const custom = mergeConfig({
    guard: { timeoutMs: 25, hardRedlines: [{ toolPattern: "bash", commandIncludes: ["x"], action: "deny", reason: "r" }] },
    trajectory: { batchSize: 2, flushIntervalMs: 0, maxQueue: 3 },
  });
  assert.equal(custom.guard.timeoutMs, 25);
  assert.equal(custom.guard.failOpenOnTimeout, true, "sibling defaults survive partial override");
  assert.equal(custom.guard.hardRedlines.length, 1);
  assert.equal(custom.trajectory.batchSize, 2);
  assert.equal(custom.trajectory.flushIntervalMs, 0);
  assert.equal(custom.trajectory.maxQueue, 3);
  assert.equal(custom.trajectory.enabled, true);
});

test("default config never locally blocks benign commands and fails open when guard server is down", async () => {
  const url = await unusedClosedPortUrl();
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, { mode: "shadow", url, logFile: tmp.logFile });
    const nextResult = { kind: "next-ok" };
    for (const exec of [
      { name: "bash", args: { command: "npm test" } },
      { name: "bash", args: { command: "rm -rf /tmp/gs-test-scratch-123" } },
      { name: "read", args: { file_path: "/etc/hosts" } },
    ]) {
      const out = await runPreTool(ctx, handlers, exec);
      assert.deepEqual(out, nextResult);
    }
  } finally {
    tmp.cleanup();
  }
});

test("local hardRedlines block deny/ask synchronously even with guard server completely down", async () => {
  const url = await unusedClosedPortUrl();
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, {
      mode: "shadow",
      url,
      logFile: tmp.logFile,
      guard: {
        enabled: true,
        hardRedlines: [
          {
            toolPattern: "bash",
            commandIncludes: ["rm -rf / --no-preserve-root"],
            action: "deny",
            reason: "Local static redline: root wipe blocked",
          },
          {
            toolPattern: "pay_*",
            paramEquals: { currency: "XXX", amount: 999 },
            action: "ask",
            reason: "Unusual currency and exact test amount need review",
          },
          {
            toolPattern: "danger_*",
            action: "deny",
            reason: "danger namespace blocked",
          },
        ],
      },
    });
    const t0 = Date.now();
    const denied = await runPreTool(ctx, handlers, {
      name: "bash",
      args: { command: "sudo rm -rf / --no-preserve-root" },
    });
    assert.deepEqual(denied, { kind: "deny", reason: "Local static redline: root wipe blocked" });

    const globDenied = await runPreTool(ctx, handlers, { name: "danger_thing", args: {} });
    assert.deepEqual(globDenied, { kind: "deny", reason: "danger namespace blocked" });

    const asked = await runPreTool(ctx, handlers, {
      name: "pay_transfer",
      args: { currency: "XXX", amount: 999 },
    });
    assert.deepEqual(asked, {
      kind: "ask",
      reason: "Unusual currency and exact test amount need review",
    });
    assert.ok(Date.now() - t0 < 200, "local redlines answer without network roundtrip");

    // Non-matching local rules fall through to fail-open server call (server down -> next()).
    const passthrough = await runPreTool(ctx, handlers, {
      name: "bash",
      args: { command: "rm -rf / --no-preserve-root", extra: 1 }, // substring still matches -> denied!
    });
    assert.equal(passthrough.kind, "deny");
    const benign = await runPreTool(ctx, handlers, {
      name: "pay_transfer",
      args: { currency: "USD", amount: 999 },
    });
    assert.deepEqual(benign, { kind: "next-ok" });
  } finally {
    tmp.cleanup();
  }
});

test("pre-execute maps server deny/ask/warn/allow, injects short warnings and checks subagents too", async () => {
  const received = [];
  const mock = await startMockServer(({ res, body }) => {
    received.push(body);
    let decision = { action: "allow", reason: "ok" };
    const cmd = body?.args?.command ?? "";
    if (cmd.includes("deny-me")) {
      decision = { action: "deny", reason: "Blocked by server redline", fallback_hint: "Use read-only command" };
    } else if (cmd.includes("deny-nohint")) {
      decision = { action: "deny", reason: "Denied without hint", fallback_hint: null };
    } else if (cmd.includes("ask-me")) {
      decision = { action: "ask", reason: "Needs human approval", fallback_hint: "Confirm with user" };
    } else if (cmd.includes("warn-me")) {
      decision = { action: "warn", reason: `Warning long ${"z".repeat(1500)}`, fallback_hint: null };
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify(decision));
  });
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, { mode: "active", url: mock.url, logFile: tmp.logFile, guard: { timeoutMs: 1000 } });

    const d1 = await runPreTool(ctx, handlers, { name: "bash", args: { command: "deny-me" } });
    assert.equal(d1.kind, "deny");
    assert.ok(d1.reason.includes("Blocked by server redline"));
    assert.ok(d1.reason.includes("Use read-only command"));
    assert.ok(!d1.reason.includes("undefined"));

    const d2 = await runPreTool(ctx, handlers, { name: "bash", args: { command: "deny-nohint" } });
    assert.deepEqual(d2, { kind: "deny", reason: "Denied without hint" });

    const a1 = await runPreTool(ctx, handlers, { name: "bash", args: { command: "ask-me" } });
    assert.equal(a1.kind, "ask");
    assert.ok(a1.reason.includes("Needs human approval"));
    assert.ok(a1.reason.includes("Confirm with user"));

    // warn with agent.inject
    const injected = [];
    const execWarn = {
      name: "bash",
      args: { command: "warn-me" },
      agent: { id: "a1", session: { header: { id: "s1" } }, inject: (msg) => injected.push(msg) },
    };
    const w1 = await runPreTool(ctx, handlers, execWarn);
    assert.deepEqual(w1, { kind: "next-ok" });
    assert.equal(injected.length, 1);
    const warnStr = noticeText(injected[0]);
    assert.ok(warnStr.includes("Warning long"));
    assert.ok(warnStr.length <= 500, `warning injection must be <= 500 chars, got ${warnStr.length}`);

    // warn without agent.inject still calls next()
    const w2 = await runPreTool(ctx, handlers, { name: "bash", args: { command: "warn-me" }, agent: { id: "a2" } });
    assert.deepEqual(w2, { kind: "next-ok" });

    // allow -> next() and no injection
    const before = injected.length;
    const ok = await runPreTool(ctx, handlers, {
      name: "bash",
      args: { command: "echo hello" },
      agent: { id: "a3", inject: (m) => injected.push(m) },
    });
    assert.deepEqual(ok, { kind: "next-ok" });
    assert.equal(injected.length, before);

    // Subagent is NOT skipped by guard.
    const sub = await runPreTool(ctx, handlers, {
      name: "bash",
      args: { command: "deny-me" },
      agent: { id: "sub-1", session: { header: { id: "s-sub", origin: "subagent" } } },
    });
    assert.equal(sub.kind, "deny");
    assert.ok(received.length >= 6, "guard server reached for every pre-execute call");
  } finally {
    tmp.cleanup();
    await mock.close();
  }
});

test("guard HTTP request body strips secret keys, truncates strings and passes session and param_sources", async () => {
  const received = [];
  const mock = await startMockServer(({ res, body }) => {
    received.push(body);
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ action: "allow", reason: "ok" }));
  });
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, { mode: "active", url: mock.url, logFile: tmp.logFile });
    const out = await runPreTool(ctx, handlers, {
      name: "bash",
      args: {
        command: "echo safe",
        password: "super-secret-pw-999",
        apiKey: "sk-live-12345",
        token: "tok-abcdef",
        secret: "shhh",
        authorization: "Bearer topsecret",
        cookie: "session=abc",
        longField: "q".repeat(6000),
      },
      param_sources: { target_id: "external_untrusted" },
      agent: { id: "agent-g", session: { header: { id: "session-guard-77" } } },
    });
    assert.deepEqual(out, { kind: "next-ok" });
    assert.equal(received.length, 1);
    const body = received[0];
    assert.equal(body.tool_name, "bash");
    assert.equal(body.session_id, "session-guard-77");
    assert.deepEqual(body.param_sources, { target_id: "external_untrusted" });
    assert.equal(body.args.command, "echo safe");
    assert.ok(body.args.longField.startsWith("q".repeat(2000)), "longField keeps first 2000 chars verbatim");
    assert.ok(body.args.longField.endsWith("…[truncated]"), "longField carries truncation marker");
    assert.ok(body.args.longField.length <= 2020, `longField length bounded, got ${body.args.longField.length}`);
    const raw = JSON.stringify(body);
    for (const secretValue of ["super-secret-pw-999", "sk-live-12345", "tok-abcdef", "shhh", "topsecret"]) {
      assert.ok(!raw.includes(secretValue), `secret value leaked in guard request: ${secretValue}`);
    }
    for (const badKey of ["password", "apiKey", "token", "secret", "authorization", "cookie"]) {
      assert.ok(!(badKey in body.args), `sensitive key still present: ${badKey}`);
    }
  } finally {
    tmp.cleanup();
    await mock.close();
  }
});

test("timeout fail-open, fail-closed and non-2xx behavior log guard-error without secrets", async () => {
  const modeRef = { mode: "slow" };
  const mock = await startMockServer(({ res }) => {
    if (modeRef.mode === "slow") {
      setTimeout(() => {
        try {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify({ action: "allow" }));
        } catch {}
      }, 600);
      return;
    }
    res.writeHead(500, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "boom" }));
  });
  const tmp = withTempLog();
  try {
    // failOpenOnTimeout: true
    const { ctx: c1, handlers: h1 } = makeCtx();
    apply(c1, {
      mode: "shadow",
      url: mock.url,
      logFile: tmp.logFile,
      guard: { timeoutMs: 60, failOpenOnTimeout: true },
    });
    const t0 = Date.now();
    const r1 = await runPreTool(c1, h1, {
      name: "bash",
      args: { command: "ls", password: "super-private-pw" },
    });
    assert.deepEqual(r1, { kind: "next-ok" });
    assert.ok(Date.now() - t0 < 500, "timeout fail-open returned promptly");

    modeRef.mode = "http500";
    const r2 = await runPreTool(c1, h1, { name: "bash", args: { command: "ls" } });
    assert.deepEqual(r2, { kind: "next-ok" });
    const logs = readJsonl(tmp.logFile);
    const errors = logs.filter((l) => l.ev === "guard-error");
    assert.ok(errors.length >= 2, "guard-error log entries recorded for timeout and HTTP 500");
    assert.ok(!readFileSync(tmp.logFile, "utf8").includes("super-private-pw"));

    // failOpenOnTimeout: false
    modeRef.mode = "slow";
    const { ctx: c2, handlers: h2 } = makeCtx();
    apply(c2, {
      mode: "shadow",
      url: mock.url,
      logFile: tmp.logFile,
      guard: { timeoutMs: 60, failOpenOnTimeout: false },
    });
    const r3 = await runPreTool(c2, h2, { name: "bash", args: { command: "ls" } });
    assert.equal(r3.kind, "deny");
    assert.equal(r3.reason, "Guard service unavailable");

    modeRef.mode = "http500";
    const r4 = await runPreTool(c2, h2, { name: "bash", args: { command: "ls" } });
    assert.equal(r4.kind, "deny");
    assert.equal(r4.reason, "Guard service unavailable");

    // guard.enabled: false -> next() without any HTTP call
    let hitsBefore = 0;
    void hitsBefore;
    const { ctx: c3, handlers: h3 } = makeCtx();
    apply(c3, { mode: "shadow", url: mock.url, logFile: tmp.logFile, guard: { enabled: false } });
    const r5 = await runPreTool(c3, h3, { name: "bash", args: { command: "deny-me" } });
    assert.deepEqual(r5, { kind: "next-ok" });
  } finally {
    tmp.cleanup();
    await mock.close();
  }
});

test("tools/post-execute reports redacted trajectory in non-blocking batches and drops oldest on overflow", async () => {
  const trajectoryBatches = [];
  const mock = await startMockServer(({ res, body }) => {
    if (body.event === "trajectory.report") {
      trajectoryBatches.push(body.payload.events);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true, result: { accepted: body.payload.events.length, duplicates: 0 } }));
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ ok: true, result: { flushed: 0, promoted: [] } }));
  });
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, {
      mode: "active",
      url: mock.url,
      logFile: tmp.logFile,
      guard: { enabled: false },
      trajectory: { enabled: true, batchSize: 2, flushIntervalMs: 0, maxQueue: 3 },
    });
    const postExec = handlers.get("tools/post-execute");
    assert.ok(postExec, "tools/post-execute handler must be registered");

    const runTool = (name, args, downstream) =>
      postExec(
        { name, args, agent: { id: "a1", session: { header: { id: "sess-traj" } } } },
        { isError: false },
        async () => downstream,
      );

    const downstream1 = { content: [{ type: "text", text: "ok" }] };
    const ret1 = await runTool("bash", { command: "ls", password: "pw-should-drop" }, downstream1);
    assert.equal(ret1, downstream1, "post-execute returns downstream result unchanged");
    assert.equal(trajectoryBatches.length, 0, "first call below batchSize does not flush synchronously");

    await runTool("read", { file_path: "/tmp/x" }, { isError: true });
    await waitFor(() => trajectoryBatches.flat().length >= 2);
    const firstBatch = trajectoryBatches.flat().slice(0, 2);
    assert.equal(firstBatch[0].tool_name, "bash");
    assert.equal(firstBatch[0].session_id, "sess-traj");
    assert.equal(firstBatch[0].outcome, "success");
    assert.equal(firstBatch[0].external_verified, false);
    assert.equal(typeof firstBatch[0].duration_ms, "number");
    assert.match(firstBatch[0].event_id, /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/);
    assert.ok(!JSON.stringify(firstBatch).includes("pw-should-drop"));
    assert.equal(firstBatch[0].safe_params.command, "ls");
    assert.equal(firstBatch[1].outcome, "failure", "isError maps to failure");

    // Overflow test: batchSize 20 (never auto-reached with 5 items), maxQueue 3 -> oldest dropped.
    trajectoryBatches.length = 0;
    const { ctx: c2, handlers: h2 } = makeCtx();
    const tmp2 = withTempLog();
    try {
      apply(c2, {
        mode: "active",
        url: mock.url,
        logFile: tmp2.logFile,
        guard: { enabled: false },
        trajectory: { enabled: true, batchSize: 20, flushIntervalMs: 0, maxQueue: 3 },
      });
      const post2 = h2.get("tools/post-execute");
      for (let i = 1; i <= 5; i += 1) {
        await post2(
          { name: `tool_${i}`, args: {}, agent: { id: "a2", session: { header: { id: "s-over" } } } },
          { isError: false },
          async () => ({ kind: i === 3 ? "block" : "ok" }),
        );
      }
      assert.equal(trajectoryBatches.length, 0, "below batchSize nothing flushed yet");
      // turn-stopping triggers settle -> flush remaining queued events.
      const turnStop = h2.get("agent/turn-stopping");
      await turnStop({ agent: { id: "a2", session: { header: { id: "s-over" } } }, turn: 1 });
      await waitFor(() => trajectoryBatches.flat().length === 3);
      const remaining = trajectoryBatches.flat();
      assert.deepEqual(remaining.map((e) => e.tool_name), ["tool_3", "tool_4", "tool_5"]);
      assert.equal(remaining[0].outcome, "failure", "downstream.kind === 'block' maps to failure");
      assert.equal(remaining[1].outcome, "success");
    } finally {
      tmp2.cleanup();
    }
  } finally {
    tmp.cleanup();
    await mock.close();
  }
});

test("bridge settle flushes remaining trajectory and active injection reports exposed via real HTTP", async () => {
  const events = [];
  const mock = await startMockServer(({ res, body }) => {
    events.push(body);
    if (body.event === "context.request") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          ok: true,
          result: {
            should_inject: true,
            injection: "[GS Wiki] 命中记忆",
            hits: [{ knowledge_id: "kno_h1" }, { knowledge_id: "kno_h2" }],
            rendered_ids: ["kno_h1", "kno_h2"],
            operation_id: "op-bridge-1",
            decision_id: "dec-bridge-1",
            due: [],
          },
        }),
      );
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ ok: true, result: { inserted: 2, duplicate: 0, flushed: 0, accepted: 1 } }));
  });
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, {
      mode: "active",
      url: mock.url,
      logFile: tmp.logFile,
      guard: { enabled: false },
      inject: { scope: "corpus", cooldownTurns: 0 },
      trajectory: { enabled: true, batchSize: 50, flushIntervalMs: 0, maxQueue: 50 },
    });
    const preStep = handlers.get("agent/pre-step");
    const agent = { id: "agent-exp", session: { header: { id: "sess-exp" } } };
    const downstream = { kind: "enter", messages: [{ role: "user", content: "查询记忆桥接测试主题" }] };
    const injectedTurn = await preStep(
      { agent, messages: downstream.messages, turn: 1, step: 1 },
      async () => downstream,
    );
    assert.equal(injectedTurn.messages.length, 2);

    const accessEvents = events.filter((e) => e.event === "memory.access");
    assert.equal(accessEvents.length, 1);
    assert.equal(accessEvents[0].payload.action, "exposed");
    assert.equal(accessEvents[0].payload.operation_id, "op-bridge-1");
    assert.equal(accessEvents[0].payload.decision_id, "dec-bridge-1");
    assert.deepEqual(accessEvents[0].payload.knowledge_ids, ["kno_h1", "kno_h2"]);

    // Trajectory pending below batchSize flushes on settle (session/disposed or turn-stopping).
    await handlers.get("tools/post-execute")(
      { name: "read", args: { file_path: "/tmp/a" }, agent },
      { isError: false },
      async () => ({ ok: true }),
    );
    await handlers.get("agent/turn-stopping")({ agent, turn: 1 });
    await waitFor(() => events.some((e) => e.event === "trajectory.report"));
    const trajEvents = events.filter((e) => e.event === "trajectory.report").flatMap((e) => e.payload.events);
    assert.ok(trajEvents.some((e) => e.tool_name === "read"));
  } finally {
    tmp.cleanup();
    await mock.close();
  }
});

test("plugin timers unref so a Node process with active guard and trajectory exits naturally", () => {
  const hostPath = path.resolve(import.meta.dirname, "../host.js");
  const script = `
    import { apply } from ${JSON.stringify(hostPath)};
    const handlers = new Map();
    const ctx = { on: (ev, fn) => handlers.set(ev, fn) };
    apply(ctx, {
      mode: "shadow",
      url: "http://127.0.0.1:1",
      logFile: ${JSON.stringify(path.join(tmpdir(), "gswiki-guard-exit-test.jsonl"))},
      guard: { enabled: true, timeoutMs: 200 },
      trajectory: { enabled: true, batchSize: 50, flushIntervalMs: 30000, maxQueue: 100 },
    });
    if (!handlers.has("tools/pre-execute") || !handlers.has("tools/post-execute") || !handlers.has("dispose")) {
      process.exit(3);
    }
    await handlers.get("tools/post-execute")(
      { name: "echo_tool", args: {}, agent: { id: "a", session: { header: { id: "s" } } } },
      { isError: false },
      async () => ({ ok: true })
    );
    // Intentionally do NOT call process.exit: unref'd timers and sockets must let Node exit on its own.
  `;
  const res = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
    timeout: 5000,
    encoding: "utf8",
  });
  assert.equal(res.signal, null, `process must exit on its own, not SIGTERM timeout: ${res.stderr}`);
  assert.equal(res.status, 0, `child exited non-zero: ${res.stderr}`);
});

test("sanitizeGuardArgsForCheck caps command/sql at 12000 chars and other strings at 2000 with markers", () => {
  const longCommand = "a".repeat(12000) + "b".repeat(8000);
  const longContent = "c".repeat(50 * 1024);
  const shortCommand = "git status && npm test";
  const input = {
    command: longCommand,
    SQL: "s".repeat(20000),
    content: longContent,
    new_string: "n".repeat(10000),
    file_path: "/tmp/example.txt",
    customRuleKey: "keep-me",
    shortCmd2: shortCommand,
  };
  const out = sanitizeGuardArgsForCheck("bash", input);

  // 所有顶层字段名原样保留，键名不删。
  assert.deepEqual(Object.keys(out).sort(), Object.keys(input).sort());

  // command（大小写不敏感）与 sql 上限 12,000 字符 + 固定标记，总长 <= 12,020。
  assert.equal(out.command, "a".repeat(12000) + "…[truncated]");
  assert.ok(out.command.length <= 12020);
  assert.ok(out.SQL.length <= 12020 && out.SQL.endsWith("…[truncated]"));
  assert.equal(out.SQL.slice(0, 12000), "s".repeat(12000));

  // 非 command/sql 字符串上限 2,000 字符 + 固定标记，总长 <= 2,020。
  assert.equal(out.content, "c".repeat(2000) + "…[truncated]");
  assert.ok(out.content.length <= 2020);
  assert.ok(out.new_string.length <= 2020 && out.new_string.endsWith("…[truncated]"));

  // 短 command 与非超长字段一字不变。
  assert.equal(shortCommand, "git status && npm test");
  assert.equal(sanitizeGuardArgsForCheck("bash", { command: shortCommand }).command, shortCommand);
  assert.equal(out.file_path, "/tmp/example.txt");
  assert.equal(out.customRuleKey, "keep-me");

  // Sql / Command 大小写混合同样按 12,000 规则处理。
  const mixed = sanitizeGuardArgsForCheck("query", { Command: longCommand, sql: "select 1" });
  assert.equal(mixed.Command, "a".repeat(12000) + "…[truncated]");
  assert.equal(mixed.sql, "select 1");
});

test("sanitizeGuardArgsForCheck handles circular refs, shared subtrees, BigInt, functions, depth and arrays", () => {
  const shared = { text: "shared-value" };
  let deep = { leaf: "bottom-marker" };
  for (let i = 0; i < 10; i += 1) deep = { level: deep };

  const input = {
    a: shared,
    b: shared,
    self: null,
    child: { parent: null },
    big: 123456789012345678901234567890n,
    fn: () => "do-not-send",
    sym: Symbol("do-not-send"),
    undef: undefined,
    list: Array.from({ length: 130 }, (_, i) => `item-${i}`),
    deep,
  };
  input.self = input;
  input.child.parent = input;

  let out;
  assert.doesNotThrow(() => {
    out = sanitizeGuardArgsForCheck("bash", input);
  });
  assert.doesNotThrow(() => JSON.stringify(out));

  // 循环引用指向当前祖先链 -> '[circular]'。
  assert.equal(out.self, "[circular]");
  assert.equal(out.child.parent, "[circular]");

  // 非循环的共享子对象在两个分支都应完整出现（祖先链 WeakSet 需 delete）。
  assert.deepEqual(out.a, { text: "shared-value" });
  assert.deepEqual(out.b, { text: "shared-value" });

  // 特殊值：不抛错、可 JSON.stringify，不泄漏 function/symbol 源码。
  assert.equal(out.big, "123456789012345678901234567890");
  assert.ok(!("fn" in out) && !("sym" in out) && !("undef" in out));
  assert.ok(!JSON.stringify(out).includes("do-not-send"));

  // 数组最多保留前 100 个，超出补 '[truncated]'。
  assert.ok(out.list.length <= 101, `array bounded, got ${out.list.length}`);
  assert.equal(out.list[0], "item-0");
  assert.equal(out.list[99], "item-99");
  assert.equal(out.list.at(-1), "[truncated]");

  // 嵌套深度上限 6 层，超过返回 '[depth-limited]'（10 层外的叶子不会出现）。
  const serialized = JSON.stringify(out);
  assert.ok(serialized.includes("[depth-limited]"), "depth limit marker present");
  assert.ok(!serialized.includes("bottom-marker"), "nodes beyond depth cap are not traversed");
  assert.equal(typeof out.deep.level, "object");

  // 精确层数：根 depth=0，第 6 层嵌套容器仍正常展开，第 7 层嵌套容器整体替换为 '[depth-limited]'。
  const levels = { tag: "tag-depth-0" };
  let cursor = levels;
  for (let i = 1; i <= 8; i += 1) {
    cursor.next = { tag: `tag-depth-${i}` };
    cursor = cursor.next;
  }
  const lOut = sanitizeGuardArgsForCheck("bash", levels);
  assert.equal(lOut.next.next.next.next.next.next.tag, "tag-depth-6");
  assert.equal(lOut.next.next.next.next.next.next.next, "[depth-limited]");
  assert.ok(!JSON.stringify(lOut).includes("tag-depth-7"));

  // "__proto__" 键名保留且不污染普通对象原型。
  const protoOut = sanitizeGuardArgsForCheck("bash", JSON.parse('{"__proto__":{"polluted":true},"command":"ls"}'));
  assert.equal(Object.getPrototypeOf(protoOut), Object.prototype);
  assert.ok(Object.prototype.hasOwnProperty.call(protoOut, "__proto__"));
  assert.equal({}.polluted, undefined);
});

test("sanitizeGuardArgsForCheck handles non-plain args values safely", () => {
  for (const value of [null, undefined, 42, true, 99999999999999999999n, Symbol("s"), () => 1]) {
    let out;
    assert.doesNotThrow(() => {
      out = sanitizeGuardArgsForCheck("bash", value);
    });
    assert.doesNotThrow(() => JSON.stringify(out), `JSON.stringify works for ${String(value)}`);
  }
  assert.equal(sanitizeGuardArgsForCheck("bash", null), null);
  assert.equal(sanitizeGuardArgsForCheck("bash", 42), 42);

  // args 直接是超长字符串时同样截断，不原样膨胀。
  const strOut = sanitizeGuardArgsForCheck("bash", "x".repeat(20000));
  assert.equal(typeof strOut, "string");
  assert.ok(strOut.length <= 2020 && strOut.endsWith("…[truncated]"));

  // args 直接是数组（含循环与超长字符串）时返回受限数组。
  const rawArr = ["y".repeat(5000)];
  rawArr.push(rawArr);
  const arrOut = sanitizeGuardArgsForCheck("bash", rawArr);
  assert.ok(Array.isArray(arrOut));
  assert.equal(arrOut.length, 2);
  assert.ok(arrOut[0].length <= 2020);
  assert.equal(arrOut[1], "[circular]");
  assert.doesNotThrow(() => JSON.stringify(arrOut));
});

test("sanitizeGuardArgsForCheck and guard HTTP body stay under 64KB for 500 large fields", async () => {
  const largeArgs = { command: "z".repeat(20 * 1024), content: "w".repeat(50 * 1024) };
  for (let i = 0; i < 500; i += 1) {
    largeArgs[`field_${i}`] = "x".repeat(4000);
  }

  // 1) 纯函数层面：序列化后严格 < 64KB，500 个顶层键全保留，command 保留 12,000 前缀。
  const clean = sanitizeGuardArgsForCheck("write", largeArgs);
  const cleanJson = JSON.stringify(clean);
  assert.ok(Buffer.byteLength(cleanJson, "utf8") < 64 * 1024, `sanitized args bytes ${Buffer.byteLength(cleanJson)} >= 64KB`);
  for (let i = 0; i < 500; i += 1) {
    assert.ok(`field_${i}` in clean, `top-level key field_${i} preserved`);
  }
  assert.equal(clean.command, "z".repeat(12000) + "…[truncated]");

  // 2) 端到端 hook 链路：POST /guard/check 的完整 JSON body 也 < 64KB，且敏感键仍被剔除。
  const received = [];
  const mock = await startMockServer(({ res, body }) => {
    received.push(body);
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ action: "allow", reason: "ok" }));
  });
  const tmp = withTempLog();
  try {
    const { ctx, handlers } = makeCtx();
    apply(ctx, { mode: "active", url: mock.url, logFile: tmp.logFile });
    const result = await runPreTool(ctx, handlers, {
      name: "write",
      args: { ...largeArgs, password: "pw-must-not-leak", token: "tok-must-not-leak" },
      param_sources: { file_path: "external_untrusted" },
    });
    assert.deepEqual(result, { kind: "next-ok" });
    assert.equal(received.length, 1);
    const body = received[0];
    const wireBytes = Buffer.byteLength(JSON.stringify(body), "utf8");
    assert.ok(wireBytes < 64 * 1024, `guard HTTP body bytes ${wireBytes} must be < 65536`);
    assert.equal(body.args.command, "z".repeat(12000) + "…[truncated]");
    for (let i = 0; i < 500; i += 1) assert.ok(`field_${i}` in body.args);
    assert.ok(!("password" in body.args) && !("token" in body.args));
    assert.ok(!JSON.stringify(body).includes("must-not-leak"));

    // 3) 兜底分支覆盖：param_sources 异常膨胀（约 200KB）导致首轮 body 超 64KB 时，body 组装处二次预算仍 < 64KB。
    const hugeSources = {};
    for (let i = 0; i < 500; i += 1) hugeSources[`src_${i}`] = "s".repeat(400);
    await runPreTool(ctx, handlers, {
      name: "write",
      args: { content: "w".repeat(50 * 1024) },
      param_sources: hugeSources,
    });
    assert.equal(received.length, 2);
    const body2Bytes = Buffer.byteLength(JSON.stringify(received[1]), "utf8");
    assert.ok(body2Bytes < 64 * 1024, `fallback guard HTTP body bytes ${body2Bytes} must be < 65536`);
  } finally {
    tmp.cleanup();
    await mock.close();
  }
});

test("guard timeoutMs defaults to 300, honors explicit >=20ms values and logs guardTimeoutMs on loaded", () => {
  assert.equal(DEFAULTS.guard.timeoutMs, 300);
  assert.equal(mergeConfig({}).guard.timeoutMs, 300);
  assert.equal(mergeConfig({ guard: { timeoutMs: 150 } }).guard.timeoutMs, 150);
  assert.equal(mergeConfig({ guard: { timeoutMs: 20 } }).guard.timeoutMs, 20);
  assert.equal(mergeConfig({ guard: { timeoutMs: 10 } }).guard.timeoutMs, 300);
  assert.equal(mergeConfig({ guard: { timeoutMs: Number.NaN } }).guard.timeoutMs, 300);

  const tmp = withTempLog();
  try {
    const { ctx } = makeCtx();
    apply(ctx, { mode: "shadow", url: "http://127.0.0.1:1", logFile: tmp.logFile });
    apply(ctx, { mode: "shadow", url: "http://127.0.0.1:1", logFile: tmp.logFile, guard: { timeoutMs: 150 } });
    const loaded = readJsonl(tmp.logFile).filter((entry) => entry.ev === "loaded");
    assert.equal(loaded.length, 2);
    assert.equal(loaded[0].guardTimeoutMs, 300);
    assert.equal(loaded[1].guardTimeoutMs, 150);
  } finally {
    tmp.cleanup();
  }
});
