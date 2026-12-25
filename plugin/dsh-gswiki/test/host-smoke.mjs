import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { apply, proxyTarget } from "../host.js";

const dataDir = mkdtempSync(path.join(tmpdir(), "gswiki-host-smoke-"));
process.env.GSWIKI_DATA_DIR = dataDir;
// Use the freshly built binary so the smoke test exercises the current source, not the
// packaged copy from the last release.
process.env.GSWIKI_BIN = new URL("../../../target/debug/gswiki", import.meta.url).pathname;
process.env.GSWIKI_PORT = "18123";

const listeners = new Map();
const spawned = [];
const routes = [];
const promptSections = [];

// Each agent owns its own tool registry, exactly as DSH does. The test asserts
// *which* agents were attached, so a shared registry would hide a bad filter.
function makeAgent(label, header, options = {}) {
  const registry = new Map();
  const agent = {
    label,
    session: { header },
    tools: registry,
    ctx: {
      tools: {
        register(definition) {
          if (options.registrationError) throw options.registrationError;
          registry.set(definition.name, definition);
          return () => registry.delete(definition.name);
        },
      },
      systemPrompt: {
        getSectionOrder: () => 2900,
        section(definition) {
          promptSections.push({ label, ...definition });
          return () => undefined;
        },
      },
      effect: (fn) => fn(),
    },
  };
  return agent;
}

// A root agent: the session header omits `origin`, which is how DSH says
// "ordinary Session" (see dsh-session/src/types.ts). The mock must mirror the
// real shape — a mock built on a removed API is how a broken plugin passes CI.
const rootAgent = makeAgent("root-1", { id: "session-root-1" });

// A subagent child: `origin: "subagent"` is the classification DSH documents
// (parentSession presence is explicitly not). It must not receive the tool.
const subAgent = makeAgent("sub-1", {
  id: "a1b2c3d4-0000-4000-8000-000000000001",
  origin: "subagent",
  parentSession: "session-root-1",
});

const ctx = {
  logger: { info: () => undefined, warn: () => undefined, error: () => undefined },
  agents: {
    // DSH 0.3.0-rc.3 exposes `list()` over every live agent; `roots()` is gone.
    list: () => [rootAgent, subAgent],
  },
  subprocess: {
    spawn(spec) {
      const child = spawn(spec.argv[0], spec.argv.slice(1), {
        cwd: spec.cwd,
        stdio: ["ignore", "pipe", "pipe"],
        env: { ...process.env, ...(spec.env ?? {}) },
      });
      const done = new Promise((resolve, reject) => {
        child.once("error", reject);
        child.once("exit", (code, signal) => resolve({ code, signal }));
      });
      const handle = { done, kill: () => child.kill("SIGTERM") };
      spawned.push(handle);
      return handle;
    },
  },
  inject(_dependencies, fn) {
    fn({
      webServer: {
        register(route) {
          routes.push(route);
          return () => undefined;
        },
      },
    });
  },
  effect: (fn) => fn(),
  on(name, fn) {
    listeners.set(name, fn);
  },
};

const logLines = [];
const originalLog = console.log;
console.log = (...args) => {
  logLines.push(args.map(String).join(" "));
  originalLog(...args);
};
const warnings = [];
const originalWarn = console.warn;
console.warn = (...args) => {
  warnings.push(args.map(String).join(" "));
  originalWarn(...args);
};

try {
  apply(ctx);
  assert.ok(rootAgent.tools.has("gswiki"), "root agent receives the gswiki tool");
  assert.equal(subAgent.tools.size, 0, "subagent does not receive the gswiki tool");
  assert.ok(promptSections.some((section) => section.label === "root-1"));
  assert.ok(!promptSections.some((section) => section.label === "sub-1"));
  assert.ok(routes.some((route) => route.path === "/gswiki"));

  // The `agent/created` path must apply the same filter as the startup sweep.
  const created = listeners.get("agent/created");
  assert.equal(typeof created, "function", "the host listens for agent/created");
  created({ agent: subAgent });
  assert.equal(subAgent.tools.size, 0, "a subagent created later is not attached");

  // A second root agent created at runtime does receive the tool.
  const laterRoot = makeAgent("root-2", { id: "session-root-2" });
  created({ agent: laterRoot });
  assert.ok(laterRoot.tools.has("gswiki"), "a root agent created later is attached");

  // Optional tool registration must not abort DSH's serial agent/created dispatch.
  const failingRoot = makeAgent(
    "root-failing",
    { id: "session-root-failing" },
    { registrationError: new Error("simulated registration failure") },
  );
  assert.doesNotThrow(
    () => created({ agent: failingRoot }),
    "a registration failure does not escape agent/created",
  );
  assert.ok(
    warnings.some((line) =>
      line.includes("agent tool registration skipped") &&
      line.includes("simulated registration failure")
    ),
    "the skipped registration retains its original error in the warning",
  );

  const tool = rootAgent.tools.get("gswiki");
  // DSH rejects a session whose tool omits the output contract, so the smoke
  // test asserts it the same way the host does.
  assert.ok(tool.output, "tool declares an output definition");
  assert.equal(typeof tool.output.render, "function", "output.render is callable");
  assert.ok(tool.output.schema && typeof tool.output.schema === "object", "output.schema is an object");
  const rendered = tool.output.render({ action: "mine" }, { count: 3, audit_status: "executing" });
  assert.ok(Array.isArray(rendered) && rendered[0]?.type === "text", "output.render returns content blocks");

  const mined = await tool.execute({ action: "mine", query: "知识", limit: 3 });
  assert.ok(Array.isArray(mined.nodes));
  assert.ok(mined.data_policy.quality_independent_of_model_confidence);
  const review = await tool.execute({ action: "review" });
  assert.ok(Array.isArray(review.items));
  assert.ok(review.diagnostics);

  // The /gswiki route must stay on the loopback backend: `//host` is protocol-relative
  // and would turn the route into an open proxy (with the caller's headers attached).
  const base = "http://127.0.0.1:18092";
  assert.equal(proxyTarget(base, "/gswiki//evil.example/x").url, undefined);
  assert.equal(proxyTarget(base, "/gswiki/../x").url, undefined);
  // A path that is not under the prefix is still a path on the loopback backend, not
  // another host; the origin assertion is what rules out the open-proxy case.
  assert.equal(proxyTarget(base, "/elsewhere").url.origin, base);
  assert.equal(proxyTarget(base, "/gswiki/api/v1/health").url.origin, base);
  assert.equal(proxyTarget(base, "/gswiki").redirect, "/gswiki/");

  const waitFor = async (predicate, timeoutMs = 5000) => {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return true;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  return false;
};

// Supervision: kill the real service and expect the host to bring up a new process.
// The pid file is written by `serve` itself, so this also covers that contract.
const pidPath = path.join(dataDir, "gswiki.pid");
assert.ok(
  await waitFor(() => existsSync(pidPath)),
  "serve writes a pid file the host can be stopped through",
);
const firstPid = readFileSync(pidPath, "utf8").trim();
assert.ok(Number(firstPid) > 0, "pid file contains a process id");
process.kill(Number(firstPid), "SIGKILL");
assert.ok(
  await waitFor(() => {
    try {
      return readFileSync(pidPath, "utf8").trim() !== firstPid;
    } catch {
      return false;
    }
  }, 15000),
  "the host restarts a crashed server with a new process",
);
assert.ok(
  logLines.filter((line) => line.includes("starting server")).length >= 2,
  "restart is visible in the host log",
);

console.log("dsh-gswiki host smoke test passed: server, route, proxy target, agent tool, mining, review, restart");
} finally {
  console.warn = originalWarn;
  console.log = originalLog;
  if (listeners.has("dispose")) await listeners.get("dispose")();
  rmSync(dataDir, { recursive: true, force: true });
}
