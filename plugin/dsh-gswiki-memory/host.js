/**
 * dsh-gswiki-memory — 把 DSH 的会话生命周期接到 GS Wiki（MSP 协议）。
 *
 * 四个连接点，对应记忆系统的四个动作：
 *
 *  1. agent/pre-step      → context.request   取上下文并注入本轮
 *  2. agent/error         → signal.failure    失败是可靠的负信号，自动记录
 *     agent/request-error → signal.failure
 *  3. agent/turn-stopping → lifecycle.end     结算暂存区，让沉淀真正可被检索
 *     session/disposed    → lifecycle.end
 *  4. agent/turn-stopping → steer（可选）      本轮有沉淀价值时提醒一次
 *
 * 为什么成功不自动记录：一次 assistant 回复不等于"做对了"。判成功需要用户
 * 确认或工具结果，那属于"记反馈"（signal.feedback），由用户或宿主判定。
 * 失败没有这种歧义，所以自动记录。
 *
 * 协议说明见 docs/MSP.md。
 */

import { appendFileSync, chmodSync, mkdirSync, readFileSync } from "node:fs";
import { randomUUID } from "node:crypto";
import path from "node:path";

const name = "dsh-gswiki-memory";
const inject = [];

const DEFAULTS = {
  enabled: true,
  mode: "shadow", // shadow | active | off
  url: "http://127.0.0.1:18092",
  logFile: "/tmp/dsh-runtime/gswiki-memory.jsonl",
  // Recall is ~120ms warm; a 3s ceiling bounds a bad turn to a skipped injection.
  requestTimeoutMs: 3000,
  inject: {
    enabled: true,
    memoryLimit: 3,
    maxChars: 1200,
    maxQueryChars: 400,
    minPromptChars: 2,
    // 注入范围：
    //   "allowlist"（默认）— 只注入白名单里的记忆，避免把全图文档片段灌进 prompt；
    //   "corpus"           — 放开限制，注入整个语料的检索结果。
    // 白名单加载失败时按 fail closed 处理：宁可不注入，也不灌噪音。
    scope: "allowlist",
    allowlistFile: null,
    allowlist: null,
  },
  review: {
    enabled: true,
    maxDue: 2,
  },
  deposit: {
    enabled: true,
    minToolCalls: 6,
    maxSteerPerTurn: 1,
    maxSteerPerSession: 4,
    requireConfirm: true,
  },
  signal: {
    // Record failures automatically. Off by default in shadow mode so a double-run
    // comparison stays clean; active mode turns it on.
    enabled: true,
    maxTextChars: 300,
  },
};

function mergeConfig(raw = {}) {
  const config = { ...DEFAULTS, ...raw };
  for (const section of ["inject", "review", "deposit", "signal"]) {
    config[section] = { ...DEFAULTS[section], ...(raw[section] ?? {}) };
  }
  if (!["shadow", "active", "off"].includes(config.mode)) config.mode = "shadow";
  return config;
}

/** Append one operational record.
 *
 * Only metadata is recorded: no prompt text, no knowledge titles, no injection
 * preview. The log is a diagnostic trail, not a second copy of the corpus.
 */
function log(config, record) {
  try {
    mkdirSync(path.dirname(config.logFile), { recursive: true });
    appendFileSync(
      config.logFile,
      `${JSON.stringify({ ts: new Date().toISOString(), ...record })}\n`,
      { mode: 0o600 },
    );
  } catch {
    // Logging must never break a turn.
  }
}

/** Collect the text of the latest user messages (the injection trigger). */
function textOf(messages) {
  if (!Array.isArray(messages)) return "";
  const parts = [];
  for (let index = messages.length - 1; index >= 0 && parts.length < 2; index -= 1) {
    const message = messages[index];
    if (!message || typeof message !== "object") continue;
    const role = message.role ?? message.author;
    if (role !== "user") continue;
    const content = message.content;
    if (typeof content === "string") {
      parts.unshift(content);
    } else if (Array.isArray(content)) {
      const text = content
        .filter((block) => block && block.type === "text" && typeof block.text === "string")
        .map((block) => block.text)
        .join("\n");
      if (text) parts.unshift(text);
    }
  }
  return parts.join("\n\n").trim().slice(0, 4000);
}

/** Subagent sessions should not receive deposit steering or their own signals.
 *
 * DSH marks a subagent session through the session header origin, not through
 * the agent id shape: ids are opaque and a root session can be rewound or
 * forked, so the header is the only stable signal.
 */
function isSubagent(agent) {
  const origin = agent?.session?.header?.origin;
  if (typeof origin === "string") return origin === "subagent";
  return false;
}

/** The local owner credential, if the service minted one. */
function readOwnerToken(config) {
  const fromEnv = process.env.GSWIKI_OWNER_TOKEN;
  if (fromEnv && fromEnv.trim()) return fromEnv.trim();
  const root = process.env.GSWIKI_DATA_DIR ?? path.join(process.env.HOME ?? "", ".gswiki", "data");
  try {
    return readFileSync(path.join(root, "owner.token"), "utf8").trim();
  } catch {
    return "";
  }
}

/**
 * Resolve the ids this bridge is allowed to inject.
 *
 * Returns `null` when the caller must not inject at all. This is the fail-closed
 * half of the constraint: a missing or unreadable allowlist means "inject nothing",
 * not "inject everything" — the whole corpus is dominated by imported document
 * sections, and dropping those into a turn is noise, not memory.
 *
 * A caller that explicitly wants the whole corpus sets `inject.scope: "corpus"`.
 */
function loadAllowlist(config) {
  if (config.inject.scope === "corpus") return { ids: null, source: "corpus" };
  if (Array.isArray(config.inject.allowlist)) {
    return { ids: new Set(config.inject.allowlist.filter(Boolean)), source: "config" };
  }
  if (config.inject.allowlistFile == null) {
    return { ids: null, source: "unavailable: no allowlist configured" };
  }
  const file = config.inject.allowlistFile;
  try {
    const ids = JSON.parse(readFileSync(file, "utf8"));
    return { ids: new Set(Array.isArray(ids) ? ids.filter(Boolean) : []), source: file };
  } catch (error) {
    return { ids: null, source: `unavailable: ${String(error).slice(0, 120)}` };
  }
}

/** Send one MSP event. */
async function sendEvent(config, event, payload, extra = {}) {
  const token = readOwnerToken(config);
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  const response = await fetch(`${config.url.replace(/\/$/, "")}/api/v1/msp`, {
    method: "POST",
    headers,
    body: JSON.stringify({
      protocol: "msp/1",
      harness: "dsh",
      session_id: extra.sessionId ?? null,
      agent_id: extra.agentId ?? null,
      event,
      payload: payload ?? {},
    }),
    signal: AbortSignal.timeout(config.requestTimeoutMs),
  });
  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(`gswiki msp ${event} -> ${response.status} ${body.slice(0, 120)}`);
  }
  const body = await response.json().catch(() => ({}));
  return body?.result ?? {};
}

/** A readable one-line description of an unknown error value. */
function describeError(error) {
  if (!error) return "unknown error";
  if (typeof error === "string") return error;
  if (typeof error.message === "string") return error.message;
  try {
    return JSON.stringify(error).slice(0, 200);
  } catch {
    return String(error);
  }
}

const CAPTURE_TOOLS =
  /^mcp__(abacus_memory|abacus_kb|kb-hybrid|gswiki)__(memory_write|memory_batch_import|memory_capture|write|batch_import|capture)$/;

function apply(ctx, rawConfig = {}) {
  const config = mergeConfig(rawConfig);
  if (!config.enabled || config.mode === "off") return;

  log(config, { ev: "loaded", mode: config.mode, url: config.url });

  const allowlist = loadAllowlist(config);
  log(config, {
    ev: "allowlist",
    source: allowlist.source,
    size: allowlist.ids ? allowlist.ids.size : null,
    scope: config.inject.scope,
  });

  const currentTurn = new Map();
  const lastPrompt = new Map();
  // 会话级注入历史（FIFO，上限 = memoryLimit*3）：检索对重复 query 是无状态的，
  // 不排重时同一批记忆会每轮重复注入。把最近注入的 id 作为 exclude 传回服务端，
  // 让位给次优候选；窗口刻意小，避免长期排除把相关记忆饿死。
  const recentInjected = new Map();
  const recentKey = (agent) =>
    agent?.session?.header?.id ?? agent?.id ?? "global";
  const recentCap = Math.max(config.inject.memoryLimit * 3, 3);
  const stats = new Map();
  const statOf = (agent, turn) => {
    const key = `${agent?.id ?? "global"}:${turn}`;
    let value = stats.get(key);
    if (!value) {
      value = { calls: 0, captured: false, steers: 0 };
      stats.set(key, value);
    }
    return value;
  };

  // ── 1. 取上下文 ────────────────────────────────────────────────────
  ctx.on("agent/pre-step", async ({ agent, messages, turn, step }, next) => {
    const downstream = await next();
    try {
      if (downstream?.kind !== "enter" || !Array.isArray(downstream.messages)) return downstream;
      if (step !== 1) return downstream;
      const agentId = agent?.id ?? "global";
      currentTurn.set(agentId, turn);
      const prompt = textOf(messages);
      if (prompt.length > 0) lastPrompt.set(agentId, prompt.slice(0, 400));
      if (!config.inject.enabled) return downstream;
      if (prompt.length < config.inject.minPromptChars) return downstream;
      const query = prompt.slice(0, config.inject.maxQueryChars);

      // Fail closed: an allowlist that could not be resolved must not silently widen
      // into a whole-corpus injection. Corpus scope is the explicit opt-out: it
      // carries ids === null from loadAllowlist, and must skip this guard — treating
      // its null as "unavailable" made the whole corpus mode unreachable.
      const corpus = allowlist.source === "corpus";
      if (!corpus && (!allowlist.ids || allowlist.ids.size === 0)) {
        log(config, {
          ev: "inject-blocked",
          key: agentId,
          turn,
          reason: allowlist.ids ? "allowlist empty" : allowlist.source,
        });
        return downstream;
      }

      const recent = recentInjected.get(recentKey(agent)) ?? [];
      const result = await sendEvent(
        config,
        "context.request",
        {
          prompt: query,
          max_chars: config.inject.maxChars,
          memory_limit: config.inject.memoryLimit,
          due_limit: config.review.enabled ? config.review.maxDue : 0,
          // undefined 字段被 JSON.stringify 丢弃，服务端按 None 处理即全语料。
          allowlist: corpus ? undefined : [...allowlist.ids],
          exclude: recent.length > 0 ? [...recent] : undefined,
        },
        { sessionId: agent?.session?.header?.id, agentId },
      ).catch(() => null);

      if (!result || !result.should_inject || !result.injection) {
        log(config, {
          ev: "inject-miss",
          key: agentId,
          turn,
          queryChars: query.length,
          candidates: result?.hits?.length ?? 0,
        });
        return downstream;
      }

      const text = result.injection;
      // 登记本轮注入的 id：shadow 模式也登记，切流后排重立即生效。
      const hitIds = Array.isArray(result.hits)
        ? result.hits
            .map((hit) => hit?.knowledge_id)
            .filter((id) => typeof id === "string" && id.length > 0)
        : [];
      if (hitIds.length > 0) {
        const key = recentKey(agent);
        const merged = [...recent, ...hitIds.filter((id) => !recent.includes(id))];
        recentInjected.set(key, merged.slice(-recentCap));
      }
      log(config, {
        ev: config.mode === "active" ? "inject" : "shadow",
        key: agentId,
        turn,
        queryChars: query.length,
        hits: Array.isArray(result.hits) ? result.hits.length : 0,
        due: Array.isArray(result.due) ? result.due.length : 0,
        chars: text.length,
      });
      if (config.mode !== "active") return downstream;
      return {
        ...downstream,
        messages: [
          ...downstream.messages,
          {
            id: randomUUID(),
            role: "user",
            content: [{ type: "text", text }],
            source: { kind: "gswiki-memory" },
          },
        ],
      };
    } catch (error) {
      log(config, { ev: "pre-step-error", error: String(error).slice(0, 300) });
      return downstream;
    }
  });

  // ── 2. 失败信号 ────────────────────────────────────────────────────
  const recordFailure = async (agent, error, kind) => {
    try {
      if (!config.signal.enabled) return;
      if (config.mode !== "active") return;
      const agentId = agent?.id ?? "global";
      const prompt = lastPrompt.get(agentId) ?? "（未记录任务描述）";
      const message = describeError(error).slice(0, config.signal.maxTextChars);
      const result = await sendEvent(
        config,
        "signal.failure",
        { task: prompt, action: kind, result: message },
        { sessionId: agent?.session?.header?.id, agentId },
      );
      log(config, {
        ev: "signal-failure",
        key: agentId,
        kind,
        captured: Boolean(result?.captured_id),
      });
    } catch (failure) {
      log(config, { ev: "signal-error", error: String(failure).slice(0, 200) });
    }
  };

  ctx.on("agent/error", ({ agent, error } = {}) => {
    void recordFailure(agent, error, "agent error");
  });

  ctx.on("agent/request-error", async ({ agent, failure, provider } = {}, next) => {
    void recordFailure(agent, failure, `model request failed (${provider ?? "unknown"})`);
    return next();
  });

  // ── 3. 结算 ────────────────────────────────────────────────────────
  // 观察只有被结算成知识对象才会进入检索。没有这一步，记忆永远停在暂存区。
  const settle = async (agent, reason) => {
    try {
      const result = await sendEvent(
        config,
        "lifecycle.end",
        { reason },
        { sessionId: agent?.session?.header?.id, agentId: agent?.id ?? null },
      );
      log(config, {
        ev: "settle",
        key: agent?.id ?? "global",
        reason,
        flushed: result?.flushed ?? 0,
      });
      return result;
    } catch (error) {
      log(config, { ev: "settle-error", reason, error: String(error).slice(0, 200) });
      return null;
    }
  };

  ctx.on("tools/post-execute", async (exec, result, next) => {
    const downstream = await next();
    try {
      const agentId = exec?.agent?.id ?? "global";
      const stat = statOf(exec?.agent, currentTurn.get(agentId) ?? 0);
      stat.calls += 1;
      if (CAPTURE_TOOLS.test(exec?.name ?? "")) stat.captured = true;
    } catch {
      // Ignore telemetry failures.
    }
    return downstream;
  });

  const sessionSteers = new Map();

  ctx.on("agent/turn-stopping", async ({ agent, turn } = {}) => {
    // 结算先做：让这一轮记下的东西马上能被下一轮检索到。
    await settle(agent, "turn-stopping");
    try {
      if (!config.deposit.enabled) return;
      if (typeof agent?.steer !== "function") return;
      if (isSubagent(agent)) return;
      const agentId = String(agent?.id ?? "global");
      const stat = stats.get(`${agentId}:${turn}`);
      if (!stat || stat.captured) return;
      if (stat.steers >= config.deposit.maxSteerPerTurn) return;
      const sessionCount = sessionSteers.get(agentId) ?? 0;
      if (sessionCount >= config.deposit.maxSteerPerSession) return;
      if (stat.calls < config.deposit.minToolCalls) return;
      stat.steers += 1;
      sessionSteers.set(agentId, sessionCount + 1);
      const text = config.deposit.requireConfirm
        ? "[GS Wiki 记忆桥] 本轮任务产生了可沉淀的知识。若有值得长期保留的经验（偏好/决策/坑/事实/参考），请用 memory_capture 写入；不确定就跳过，不用每次都说。"
        : "[GS Wiki 记忆桥] 本轮产生了可沉淀的知识。请用 memory_capture 写入（偏好/决策/gotcha/fact/reference）。";
      log(config, {
        ev: "deposit-steer",
        key: agentId,
        turn,
        calls: stat.calls,
        sessionSteers: sessionCount + 1,
      });
      if (config.mode !== "active") return;
      agent.steer({
        id: randomUUID(),
        role: "user",
        content: [{ type: "text", text }],
        source: { kind: "gswiki-memory" },
      });
    } catch (error) {
      log(config, { ev: "steer-error", error: String(error).slice(0, 300) });
    }
  });

  ctx.on("session/disposed", (session) => {
    const sessionId = session?.agent?.session?.header?.id ?? session?.header?.id;
    if (typeof sessionId === "string") recentInjected.delete(sessionId);
    void settle(session?.agent ?? null, "session-disposed");
  });

  ctx.on("agent/disposed", ({ agent } = {}) => {
    // 释放按 agent 累积的状态，避免长跑进程无限增长。
    const agentId = agent?.id ?? "global";
    currentTurn.delete(agentId);
    lastPrompt.delete(agentId);
    sessionSteers.delete(agentId);
    recentInjected.delete(agentId);
    for (const key of [...stats.keys()]) {
      if (key.startsWith(`${agentId}:`)) stats.delete(key);
    }
  });
}

export { apply, inject, name };
export const __testing = { textOf, mergeConfig, isSubagent, describeError, loadAllowlist };
