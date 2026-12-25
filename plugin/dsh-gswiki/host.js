/**
 * dsh-gswiki — Host 半边
 * 启动本地 Rust 服务、注册 /gswiki 代理，并向根 Agent 注册自主知识整理工具。
 * 不修改现有 DSH 配置；卸载即删除插件目录并重启 DSH。
 */
import { fileURLToPath } from "node:url";
import path from "node:path";
import fs from "node:fs";
import http from "node:http";
import { spawn as spawnProcess } from "node:child_process";

export const name = "dsh-gswiki";
export const inject = ["agents"];
const DEFAULT_PORT = 18092;
const ROUTE_PREFIX = "/gswiki";

// DSH requires every tool to declare an output contract: a JSON schema plus a
// renderer that turns the returned value into transcript content blocks.
const TOOL_OUTPUT_SCHEMA = {
  type: "object",
  properties: {
    action: { type: "string" },
    summary: { type: "string" },
    count: { type: "integer" },
    snapshot_id: { type: "string" },
    audit_status: { type: "string" },
  },
  additionalProperties: true,
};

function renderToolOutput(args, value) {
  const action = typeof args?.action === "string" ? args.action : "gswiki";
  const count = typeof value === "object" && value !== null
    ? (Array.isArray(value.items) ? value.items.length
      : Array.isArray(value.proposals) ? value.proposals.length
      : Array.isArray(value.slice?.items) ? value.slice.items.length
      : typeof value.count === "number" ? value.count
      : undefined)
    : undefined;
  const parts = [`GS Wiki ${action}`];
  if (count !== undefined) parts.push(`${count} result(s)`);
  if (value?.audit_status) parts.push(`audit=${value.audit_status}`);
  if (value?.snapshot_id) parts.push(`snapshot=${value.snapshot_id}`);
  return [{
    type: "text",
    text: `${parts.join(" · ")}. Structured payload is in the tool result value; summarise it in your reply instead of restating raw fields.`,
  }];
}

const TOOL_POLICY = [
  "Use gswiki when the user asks to explore, organize, summarize, deduplicate or clean knowledge.",
  "Autonomous loop: mine evidence first, inspect pair hints and summary drafts, then submit grounded relation/summary/cleaning proposals, review the quality gate, and only then consider apply.",
  "Never invent knowledge IDs, revision IDs or evidence IDs. Similarity and model confidence are not evidence and never become a Canonical Relation by themselves.",
  "Relations and summaries require at least one existing evidence ID. Summaries must preserve the current meaning and target the exact head revision.",
  "Apply additive relation/summary proposals only when the user explicitly asked to organize or publish knowledge. Always ask the user before merge/prune, even when confirmed=true is available.",
  "Default mining hides the test split. Use evaluation_mode only for explicit evaluation and never tune prompts or thresholds on test metrics.",
  "The browser /gswiki/ workbench exposes the same proposals for inspection. Report quality-gate failures honestly instead of retrying with fabricated evidence.",
].join("\n");

const TOOL_PARAMETERS = {
  type: "object",
  properties: {
    action: {
      type: "string",
      enum: ["mine", "propose", "review", "apply", "reject", "search", "summary_draft"],
      description: "Knowledge workflow stage.",
    },
    query: { type: "string", description: "mine/search query" },
    limit: { type: "integer", minimum: 1, maximum: 100 },
    evaluation_mode: { type: "boolean" },
    model: { type: "string", description: "Model/provenance label; defaults to dsh-llm" },
    relations: { type: "array", items: { type: "object" } },
    cleaning: { type: "array", items: { type: "object" } },
    summaries: { type: "array", items: { type: "object" } },
    status: { type: "string", enum: ["proposed", "needs_evidence", "rejected", "applied"] },
    kind: { type: "string", enum: ["relation", "merge", "prune", "summary"] },
    include_test: { type: "boolean" },
    proposal_id: { type: "string" },
    knowledge_id: { type: "string" },
    confirmed: { type: "boolean" },
    reason: { type: "string" },
  },
  required: ["action"],
  additionalProperties: false,
};

function defaultDataRoot() {
  // Harness-neutral location: the knowledge service must outlive any single
  // harness and stay usable from DSH, Claude Code, WorkBuddy, etc.
  const home = process.env.HOME ?? process.env.USERPROFILE ?? ".";
  return process.env.GSWIKI_HOME
    ? path.join(process.env.GSWIKI_HOME, "data")
    : path.join(home, ".gswiki", "data");
}

function pluginDir() {
  return path.dirname(fileURLToPath(import.meta.url));
}

function ensureDir(dir) {
  if (!fs.existsSync(dir)) fs.mkdirSync(dir, { recursive: true });
}

// The proxy is the only route from the DSH web surface into the local service. A request
// like `/gswiki//evil.example/x` would otherwise resolve to another host through URL
// semantics (`//` is protocol-relative), turning the route into an open proxy that also
// forwards the caller's session headers. Only same-origin single-slash paths are allowed.
const FORWARDED_REQUEST_HEADERS = [
  "accept",
  "accept-language",
  "authorization",
  "content-type",
  "x-gswiki-harness",
  "if-none-match",
  "if-modified-since",
  "range",
  "cache-control",
];

export function proxyTarget(targetBase, rawUrl) {
  if (rawUrl === ROUTE_PREFIX) {
    return { redirect: `${ROUTE_PREFIX}/` };
  }
  let targetPath = rawUrl;
  if (targetPath.startsWith(`${ROUTE_PREFIX}/`)) {
    targetPath = targetPath.slice(ROUTE_PREFIX.length);
  }
  // A proxy target is a path, not a URL: reject absolute forms and `//host` references.
  if (!targetPath.startsWith("/") || targetPath.startsWith("//") || targetPath.includes("..")) {
    return { error: "invalid proxy target" };
  }
  const base = new URL(targetBase);
  const url = new URL(targetPath, base);
  // Belt and braces: the resolved URL must stay on the loopback backend.
  if (url.origin !== base.origin) {
    return { error: "invalid proxy target" };
  }
  return { url };
}

function forwardedHeaders(headers, host) {
  const forwarded = { host };
  for (const name of FORWARDED_REQUEST_HEADERS) {
    if (headers[name] !== undefined) forwarded[name] = headers[name];
  }
  // Cookies belong to DSH, not to gswiki (which has no cookie auth); forwarding them
  // would hand a local service the browser session for no reason.
  return forwarded;
}

function proxyHandler(targetBase, readAuthToken) {
  return (req, res) => {
    const resolved = proxyTarget(targetBase, req.url);
    if (resolved.redirect) {
      res.writeHead(308, { Location: resolved.redirect });
      res.end();
      return;
    }
    if (!resolved.url) {
      res.writeHead(400, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("invalid proxy target");
      return;
    }
    const targetUrl = resolved.url;
    const headers = forwardedHeaders(req.headers, targetUrl.host);
    // The proxied request arrives from the DSH host process, which is inside the
    // trust boundary; GS Wiki still requires a credential for write operations, so
    // the local owner token is attached here rather than being assumed.
    const token = readAuthToken();
    if (token) headers.Authorization = `Bearer ${token}`;
    const proxyReq = http.request(
      {
        hostname: targetUrl.hostname,
        port: targetUrl.port,
        path: targetUrl.pathname + targetUrl.search,
        method: req.method,
        // Explicit allowlist: never forward the whole incoming header set (cookies,
        // proxy-authorization, client-supplied forwarded headers would leak through).
        headers,
      },
      (proxyRes) => {
        res.writeHead(proxyRes.statusCode ?? 502, proxyRes.headers);
        proxyRes.pipe(res);
      }
    );
    proxyReq.on("error", (error) => {
      res.writeHead(502, { "Content-Type": "text/plain; charset=utf-8" });
      res.end(`GS Wiki backend unavailable: ${error.message}`);
    });
    req.pipe(proxyReq);
  };
}

/** The local owner credential, if one exists.
 *
 * GS Wiki treats loopback as a network location rather than an identity, so write
 * operations need the owner token. The service mints it at startup and stores it in
 * the data root; it may not exist yet on the very first call.
 */
function readOwnerToken(dataRoot) {
  const fromEnv = process.env.GSWIKI_OWNER_TOKEN;
  if (fromEnv && fromEnv.trim()) return fromEnv.trim();
  try {
    const raw = fs.readFileSync(path.join(dataRoot, "owner.token"), "utf8").trim();
    return raw || "";
  } catch {
    return "";
  }
}

function registerAgentSupport(agentCtx, baseUrl, waitForReady, readAuthToken) {
  const callApi = async (pathName, options = {}) => {
    await waitForReady();
    const token = readAuthToken();
    const authHeaders = token ? { Authorization: `Bearer ${token}` } : {};
    const response = await fetch(`${baseUrl}${pathName}`, {
      ...options,
      headers: options.body
        ? { "Content-Type": "application/json", ...authHeaders, ...(options.headers ?? {}) }
        : { ...authHeaders, ...(options.headers ?? {}) },
      signal: AbortSignal.timeout(30_000),
    });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) {
      throw new Error(body.error ?? `GS Wiki HTTP ${response.status}`);
    }
    return body;
  };

  const disposers = [agentCtx.tools.register({
    name: "gswiki",
    description: "Autonomous evidence-backed knowledge mining, summarization, deduplication and cleaning. Use the mine → propose → review → apply workflow; Canonical writes are quality-gated and audited.",
    parameters: TOOL_PARAMETERS,
    isConcurrencySafe: () => false,
    output: {
      schema: TOOL_OUTPUT_SCHEMA,
      render: renderToolOutput,
    },
    async execute(args) {
      const action = args.action;
      const query = args.query ?? "知识";
      const limit = args.limit ?? 12;
      if (action === "search") {
        return callApi("/api/v1/search", {
          method: "POST",
          body: JSON.stringify({ query, limit, max_depth: 1 }),
        });
      }
      if (action === "mine") {
        return callApi("/api/v1/workshop/mine", {
          method: "POST",
          body: JSON.stringify({ query, limit, evaluation_mode: args.evaluation_mode === true }),
        });
      }
      if (action === "summary_draft") {
        if (!args.knowledge_id) throw new Error("summary_draft requires knowledge_id");
        return callApi(`/api/v1/workshop/summaries/${encodeURIComponent(args.knowledge_id)}/draft`);
      }
      if (action === "propose") {
        return callApi("/api/v1/workshop/proposals", {
          method: "POST",
          body: JSON.stringify({
            model: args.model ?? "dsh-llm",
            actor: "dsh-root-agent",
            relations: args.relations ?? [],
            cleaning: args.cleaning ?? [],
            summaries: args.summaries ?? [],
          }),
        });
      }
      if (action === "review") {
        const params = new URLSearchParams({ limit: String(Math.min(args.limit ?? 50, 100)) });
        if (args.status) params.set("status", args.status);
        if (args.kind) params.set("kind", args.kind);
        if (args.include_test) params.set("include_test", "true");
        const [workshop, diagnostics] = await Promise.all([
          callApi(`/api/v1/workshop/proposals?${params}`),
          callApi("/api/v1/organize/diagnostics?limit=20"),
        ]);
        return { ...workshop, diagnostics };
      }
      if (action === "apply") {
        if (!args.proposal_id) throw new Error("apply requires proposal_id");
        return callApi(`/api/v1/workshop/proposals/${encodeURIComponent(args.proposal_id)}/apply`, {
          method: "POST",
          body: JSON.stringify({ confirmed: args.confirmed === true }),
        });
      }
      if (action === "reject") {
        if (!args.proposal_id || !args.reason) throw new Error("reject requires proposal_id and reason");
        return callApi(`/api/v1/workshop/proposals/${encodeURIComponent(args.proposal_id)}/reject`, {
          method: "POST",
          body: JSON.stringify({ reason: args.reason }),
        });
      }
      throw new Error(`unsupported gswiki action: ${action}`);
    },
  })];

  if (typeof agentCtx.systemPrompt?.section === "function") {
    const order = typeof agentCtx.systemPrompt.getSectionOrder === "function"
      ? agentCtx.systemPrompt.getSectionOrder("TOOL_REPORT")
      : 2900;
    disposers.push(agentCtx.systemPrompt.section({ name: "tool:gswiki", order, text: TOOL_POLICY }));
  }
  return () => {
    for (const dispose of disposers.reverse()) dispose();
  };
}

export function apply(ctx) {
  const dir = pluginDir();
  // Packaged installs use bin/gswiki; GSWIKI_BIN lets a development checkout point at
  // target/debug or target/release without replacing a tracked binary.
  const bin = process.env.GSWIKI_BIN || path.join(dir, "bin", "gswiki");
  const webRoot = path.join(dir, "web");
  // Runtime data lives outside the package tree: reinstalling the package would
  // replace node_modules and previously forked the database into stale copies.
  const dataRoot = process.env.GSWIKI_DATA_DIR ?? defaultDataRoot();
  ensureDir(dataRoot);

  if (!fs.existsSync(bin)) {
    console.error("dsh-gswiki binary missing: %s", bin);
    return;
  }
  if (!fs.existsSync(webRoot)) {
    console.error("dsh-gswiki web assets missing: %s", webRoot);
    return;
  }

  const port = Number(process.env.GSWIKI_PORT ?? DEFAULT_PORT);
  if (!Number.isInteger(port) || port < 1024 || port > 65535) {
    throw new Error("GSWIKI_PORT must be an integer within 1024..65535");
  }
  const baseUrl = `http://127.0.0.1:${port}`;

  // The service is harness-neutral: another harness (or a manual `gswiki serve`)
  // may already own it. Reuse that instance instead of fighting over the port.
  const probe = () => fetch(`${baseUrl}/api/v1/health`, { signal: AbortSignal.timeout(700) })
    .then((response) => response.ok)
    .catch(() => false);
  let child = null;
  let disposed = false;
  let restartTimer = null;
  let restartDelay = 1000;

  const startService = () => {
    if (disposed) return;
    console.log("dsh-gswiki starting server on 127.0.0.1:%d", port);
    child = spawnProcess(
      bin,
      ["serve", "--root", dataRoot, "--web", webRoot, "--listen", `127.0.0.1:${port}`],
      { cwd: dir, stdio: ["ignore", "pipe", "pipe"] }
    );
    child.stdout?.on("data", (chunk) => process.stdout.write(`[gswiki] ${chunk}`));
    child.stderr?.on("data", (chunk) => process.stderr.write(`[gswiki] ${chunk}`));
    child.on("error", (error) => {
      // Spawn failures (missing binary, no execute permission) may emit only `error`,
      // never `exit`; without this the plugin stayed dead and `child` blocked restarts.
      console.warn("dsh-gswiki server error: %s", error?.message ?? String(error));
      child = null;
      scheduleRestart();
    });
    child.on("exit", (code, signal) => {
      console.warn("dsh-gswiki server exited: code=%s signal=%s", code, signal);
      child = null;
      scheduleRestart();
    });
  };

  // A crashed server used to stay dead until DSH restarted. Restart with backoff, but
  // check health first: another owner (manual `gswiki serve`) may have taken the port.
  const scheduleRestart = () => {
    if (disposed || restartTimer) return;
    const delay = restartDelay;
    restartDelay = Math.min(restartDelay * 2, 30000);
    restartTimer = setTimeout(async () => {
      restartTimer = null;
      if (disposed || child) return;
      if (await probe()) {
        console.log("dsh-gswiki another owner is serving; not restarting");
        restartDelay = 1000;
        return;
      }
      startService();
    }, delay);
    restartTimer.unref?.();
  };

  probe().then((alive) => {
    if (alive) {
      console.log("dsh-gswiki reusing running service on 127.0.0.1:%d", port);
      return;
    }
    startService();
  });

  let readyPromise;
  let readyAt = 0;
  const waitForReady = () => {
    // A success is cached briefly (avoid a health probe per tool call) and a failure is
    // never cached: the old `readyPromise ??=` made the first failed boot permanent.
    if (readyAt && Date.now() - readyAt < 5000) return Promise.resolve();
    readyPromise ??= (async () => {
      let lastError;
      for (let attempt = 0; attempt < 60; attempt += 1) {
        try {
          const response = await fetch(`${baseUrl}/api/v1/health`, { signal: AbortSignal.timeout(1000) });
          if (response.ok) {
            readyAt = Date.now();
            return;
          }
        } catch (error) {
          lastError = error;
        }
        await new Promise((resolve) => setTimeout(resolve, 200));
      }
      readyAt = 0;
      throw new Error(`GS Wiki did not become ready: ${lastError?.message ?? "timeout"}`);
    })().finally(() => {
      readyPromise = null;
    });
    return readyPromise;
  };

  try {
    ctx.inject(["webServer"], (webCtx) => {
      const dispose = webCtx.webServer.register({
        kind: "prefix",
        path: ROUTE_PREFIX,
        handler: proxyHandler(baseUrl, () => readOwnerToken(dataRoot)),
      });
      ctx.effect(() => dispose, "dsh-gswiki: /gswiki proxy route");
    });
  } catch (error) {
    console.warn("dsh-gswiki: /gswiki route registration skipped: %s", error?.message ?? String(error));
  }

  const attached = new Map();
  // DSH 0.3.0-rc.3 不再提供 ctx.agents.roots()；list() 返回全部 Agent，
  // 需要过滤出 root 会话，避免给 subagent 重复注册工具。
  const isRootAgent = (agent) => {
    const header = agent?.session?.header;
    if (!header) return true;
    return header.origin !== "subagent";
  };
  const attach = (agent) => {
    if (attached.has(agent) || !isRootAgent(agent)) return;
    attached.set(
      agent,
      ctx.effect(() =>
        agent.ctx.effect(() =>
          registerAgentSupport(agent.ctx, baseUrl, waitForReady, () => readOwnerToken(dataRoot)),
        ),
      ),
    );
  };
  // [修改内容→影响范围→验证方式] 隔离可选工具注册异常→仅当前 Agent 缺少
  // gswiki 工具，不阻断会话创建→host-smoke 故障注入用例。
  ctx.on("agent/created", ({ agent }) => {
    try {
      attach(agent);
    } catch (error) {
      console.warn("dsh-gswiki: agent tool registration skipped: %s", error?.message ?? String(error));
    }
  });
  ctx.on("agent/disposed", ({ agent }) => {
    const detach = attached.get(agent);
    if (!detach) return;
    attached.delete(agent);
    void detach();
  });
  for (const agent of ctx.agents.list()) {
    if (!isRootAgent(agent)) continue;
    try {
      attach(agent);
    } catch (error) {
      console.warn("dsh-gswiki: agent tool registration skipped: %s", error?.message ?? String(error));
    }
  }

  ctx.on("dispose", () => {
    disposed = true;
    if (restartTimer) {
      clearTimeout(restartTimer);
      restartTimer = null;
    }
    for (const detach of attached.values()) void detach();
    attached.clear();
    try {
      child?.kill("SIGTERM");
    } catch (error) {
      console.warn("dsh-gswiki cleanup failed: %s", error?.message ?? String(error));
    }
    child = null;
  });
}
