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
import { createHash, randomUUID } from "node:crypto";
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
    sessionMaxChars: 3600,
    cooldownTurns: 1,
    maxQueryChars: 400,
    minPromptChars: 8,
    // 注入范围：
    //   "allowlist"（默认）— 只注入白名单里的记忆，避免把全图文档片段灌进 prompt；
    //   "corpus"           — 放开限制，注入整个语料的检索结果。
    // 白名单加载失败时按 fail closed 处理：宁可不注入，也不灌噪音。
    scope: "allowlist",
    allowlistFile: null,
    allowlist: null,
    memoryScope: null,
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
  for (const key of ["sessionMaxChars", "cooldownTurns"]) {
    const value = config.inject[key];
    if (!Number.isInteger(value) || value < 0) config.inject[key] = DEFAULTS.inject[key];
  }
  config.inject.invalidMemoryScope = false;
  const memoryScope = config.inject.memoryScope;
  if (memoryScope != null) {
    const valid =
      typeof memoryScope === "object" &&
      !Array.isArray(memoryScope) &&
      typeof memoryScope.scope_type === "string" &&
      memoryScope.scope_type.trim().length > 0 &&
      typeof memoryScope.scope_id === "string";
    // 只接受显式 { scope_type, scope_id }，绝不从 harness/agent/session 推导。
    config.inject.memoryScope = valid
      ? { scope_type: memoryScope.scope_type, scope_id: memoryScope.scope_id }
      : null;
    config.inject.invalidMemoryScope = !valid;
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

/** Collect only the latest user message so an older topic cannot pollute this recall. */
function textOf(messages) {
  if (!Array.isArray(messages)) return "";
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const message = messages[index];
    if (!message || typeof message !== "object") continue;
    const role = message.role ?? message.author;
    if (role !== "user") continue;
    const content = message.content;
    if (typeof content === "string") {
      return content.trim().slice(0, 4000);
    } else if (Array.isArray(content)) {
      const text = content
        .filter((block) => block && block.type === "text" && typeof block.text === "string")
        .map((block) => block.text)
        .join("\n");
      return text.trim().slice(0, 4000);
    }
    return "";
  }
  return "";
}

/** A standalone ASCII letter+digit identifier is explicit enough to retrieve directly. */
function hasStandaloneIdentifier(prompt) {
  const value = prompt.trim();
  return (
    /^[A-Za-z0-9]+$/.test(value) &&
    /[A-Za-z]/.test(value) &&
    /[0-9]/.test(value)
  );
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
async function sendEvent(config, event, payload, extra = {}, timeoutMs = config.requestTimeoutMs) {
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
    signal: AbortSignal.timeout(timeoutMs),
  });
  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(`gswiki msp ${event} -> ${response.status} ${body.slice(0, 120)}`);
  }
  const body = await response.json().catch(() => ({}));
  return body?.result ?? {};
}

function isConfirmedExposure(recorded) {
  const inserted = recorded?.inserted;
  const duplicate = recorded?.duplicate;
  return Boolean(
    recorded &&
      typeof recorded === "object" &&
      Number.isInteger(inserted) &&
      inserted >= 0 &&
      Number.isInteger(duplicate) &&
      duplicate >= 0 &&
      inserted + duplicate > 0,
  );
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
  // [修改内容→影响范围→验证方式] 会话内按 active/shadow 分离 recent IDs、字符预算和冷却；
  // 只影响 pre-step，session/disposed 与 agent/disposed 对称清理；由 bridge.test.mjs 验证。
  // recent IDs 仍是 FIFO（上限 memoryLimit*3），避免长期排除把相关记忆饿死。
  const injectionSessions = new Map();
  // [修改内容→影响范围→验证方式] active 曝光失败进入实例级有界队列，后续 pre-step/dispose 短超时补报；
  // 服务端 exposed 由 operation 派生幂等键（重投计 duplicate），不改注入预算与返回消息。
  const pendingExposures = new Map();
  const exposureScopeKey = JSON.stringify(config.inject.memoryScope ?? null);
  let exposureFlushPromise = null;
  const enqueueExposure = (item) => {
    const key = `${exposureScopeKey}:${item.operationId}`;
    if (pendingExposures.has(key)) return;
    while (pendingExposures.size >= 64) {
      const oldestKey = pendingExposures.keys().next().value;
      const dropped = pendingExposures.get(oldestKey);
      pendingExposures.delete(oldestKey);
      log(config, {
        ev: "exposure-queue-drop",
        operationId: dropped?.operationId ?? null,
        reason: "capacity",
      });
    }
    pendingExposures.set(key, item);
  };
  const sendExposureItem = (item, timeoutMs) =>
    sendEvent(
      config,
      "memory.access",
      {
        action: "exposed",
        operation_id: item.operationId,
        decision_id: item.decisionId,
        rank_state_epoch: item.rankStateEpoch,
        memory_scope: item.memoryScope ?? undefined,
        knowledge_ids: item.ids,
        occurred_at: undefined,
      },
      { sessionId: item.sessionId, agentId: item.agentId },
      timeoutMs,
    );
  const flushExposures = () => {
    if (exposureFlushPromise) return exposureFlushPromise;
    exposureFlushPromise = (async () => {
      for (const [key, item] of [...pendingExposures.entries()]) {
        try {
          const recorded = await sendExposureItem(
            item,
            Math.min(config.requestTimeoutMs, 1000),
          );
          if (!isConfirmedExposure(recorded)) throw new Error("unexpected exposure response");
          if (pendingExposures.get(key) === item) pendingExposures.delete(key);
          log(config, {
            ev: "exposure-recorded",
            mode: "active",
            operationId: item.operationId,
            count: recorded.inserted + recorded.duplicate,
          });
        } catch (error) {
          log(config, {
            ev: "exposure-error",
            mode: "active",
            operationId: item.operationId,
            count: item.ids.length,
            retry: true,
            errorName: typeof error?.name === "string" ? error.name : "Error",
          });
        }
      }
    })().finally(() => {
      exposureFlushPromise = null;
    });
    return exposureFlushPromise;
  };
  const recentKey = (agent) =>
    agent?.session?.header?.id ?? agent?.id ?? "global";
  const recentCap = Math.max(config.inject.memoryLimit * 3, 3);
  const injectionStateOf = (agent) => {
    const key = recentKey(agent);
    let modes = injectionSessions.get(key);
    if (!modes) {
      modes = {
        active: { recent: [], sessionChars: 0, lastInjectTurn: null },
        shadow: { recent: [], sessionChars: 0, lastInjectTurn: null },
      };
      injectionSessions.set(key, modes);
    }
    return config.mode === "active" ? modes.active : modes.shadow;
  };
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
      if (pendingExposures.size > 0) await flushExposures();
      const agentId = agent?.id ?? "global";
      currentTurn.set(agentId, turn);
      const prompt = textOf(messages);
      if (prompt.length > 0) lastPrompt.set(agentId, prompt.slice(0, 400));
      if (!config.inject.enabled) return downstream;
      if (config.inject.invalidMemoryScope) {
        log(config, {
          ev: "inject-blocked",
          key: agentId,
          turn,
          mode: config.mode,
          reason: "invalid_memory_scope",
        });
        return downstream;
      }
      if (prompt.length < config.inject.minPromptChars && !hasStandaloneIdentifier(prompt)) {
        return downstream;
      }
      const query = prompt.slice(0, config.inject.maxQueryChars);

      const injectionState = injectionStateOf(agent);
      const recent = injectionState.recent;
      const excludeCount = recent.length;
      const remaining = Math.max(config.inject.sessionMaxChars - injectionState.sessionChars, 0);
      if (remaining === 0) {
        log(config, {
          ev: "inject-skip",
          key: agentId,
          turn,
          reason: "budget_exhausted",
          mode: config.mode,
          excludeCount,
          sessionChars: injectionState.sessionChars,
          remaining,
        });
        return downstream;
      }
      if (
        injectionState.lastInjectTurn !== null &&
        turn - injectionState.lastInjectTurn <= config.inject.cooldownTurns
      ) {
        log(config, {
          ev: "inject-skip",
          key: agentId,
          turn,
          reason: "cooldown",
          mode: config.mode,
          excludeCount,
          sessionChars: injectionState.sessionChars,
          remaining,
        });
        return downstream;
      }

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

      const result = await sendEvent(
        config,
        "context.request",
        {
          prompt: query,
          max_chars: Math.min(config.inject.maxChars, remaining),
          memory_limit: config.inject.memoryLimit,
          due_limit: config.review.enabled ? config.review.maxDue : 0,
          // undefined 字段被 JSON.stringify 丢弃，服务端按 None 处理即全语料。
          allowlist: corpus ? undefined : [...allowlist.ids],
          exclude: excludeCount > 0 ? [...recent] : undefined,
          memory_scope: config.inject.memoryScope ?? undefined,
        },
        { sessionId: agent?.session?.header?.id, agentId },
      ).catch(() => null);

      if (!result || !result.should_inject || !result.injection) {
        log(config, {
          ev: "inject-miss",
          key: agentId,
          turn,
          mode: config.mode,
          queryChars: query.length,
          candidates: result?.hits?.length ?? 0,
          excludeCount,
          sessionChars: injectionState.sessionChars,
          remaining,
        });
        return downstream;
      }

      const text = result.injection;
      const codePoints = [...text].length;
      // 服务端可能违约超发：完整拒绝，绝不截断，也不消费任何注入状态。
      if (codePoints > remaining) {
        log(config, {
          ev: "inject-skip",
          key: agentId,
          turn,
          reason: "response_over_budget",
          mode: config.mode,
          excludeCount,
          sessionChars: injectionState.sessionChars,
          remaining,
        });
        return downstream;
      }
      // 新服务只登记实际完整渲染的 ID；旧服务无该字段时才回退到 hits。
      const hasRenderedIds = result.rendered_ids !== undefined;
      const renderedIdsSource = hasRenderedIds ? "rendered_ids" : "legacy_hits";
      const injectedIds = hasRenderedIds
        ? Array.isArray(result.rendered_ids)
          ? result.rendered_ids.filter((id) => typeof id === "string" && id.length > 0)
          : []
        : Array.isArray(result.hits)
          ? result.hits
              .map((hit) => hit?.knowledge_id)
              .filter((id) => typeof id === "string" && id.length > 0)
          : [];
      const contentHash = createHash("sha256").update(text, "utf8").digest("hex");
      const utf8Bytes = Buffer.byteLength(text, "utf8");
      // active 先构造原有尾部追加，再登记真实消费；shadow 只推进独立模拟状态。
      const activeDownstream =
        config.mode === "active"
          ? {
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
            }
          : downstream;
      if (injectedIds.length > 0) {
        const merged = [...recent, ...injectedIds.filter((id) => !recent.includes(id))];
        injectionState.recent = merged.slice(-recentCap);
      }
      injectionState.sessionChars += codePoints;
      injectionState.lastInjectTurn = turn;
      log(config, {
        ev: config.mode === "active" ? "inject" : "shadow",
        key: agentId,
        turn,
        queryChars: query.length,
        hits: Array.isArray(result.hits) ? result.hits.length : 0,
        due: Array.isArray(result.due) ? result.due.length : 0,
        chars: text.length,
        contentHash,
        utf8Bytes,
        codePoints,
        excludeCount,
        sessionChars: injectionState.sessionChars,
        remaining: Math.max(config.inject.sessionMaxChars - injectionState.sessionChars, 0),
        renderedIdsSource,
      });
      if (config.mode !== "active") return downstream;
      // 只在 active 文本真实追加进返回 messages 后登记曝光；legacy fallback 与空渲染不登记。
      const authoritativeRenderedIds = hasRenderedIds ? injectedIds : [];
      if (
        authoritativeRenderedIds.length > 0 &&
        typeof result.operation_id === "string" &&
        result.operation_id.trim().length > 0 &&
        typeof result.decision_id === "string" &&
        result.decision_id.trim().length > 0
      ) {
        try {
          const recorded = await sendEvent(
            config,
            "memory.access",
            {
              action: "exposed",
              operation_id: result.operation_id,
              decision_id: result.decision_id,
              rank_state_epoch: result.rank_state_epoch,
              memory_scope: config.inject.memoryScope ?? undefined,
              knowledge_ids: authoritativeRenderedIds,
              occurred_at: undefined,
            },
            { sessionId: agent?.session?.header?.id, agentId },
          );
          if (!isConfirmedExposure(recorded)) throw new Error("unexpected exposure response");
          const inserted = recorded.inserted;
          const duplicate = recorded.duplicate;
          log(config, {
            ev: "exposure-recorded",
            mode: "active",
            operationId: result.operation_id,
            count: inserted + duplicate,
          });
        } catch (error) {
          enqueueExposure({
            operationId: result.operation_id,
            decisionId: result.decision_id,
            rankStateEpoch: result.rank_state_epoch,
            ids: authoritativeRenderedIds,
            memoryScope: config.inject.memoryScope ?? undefined,
            sessionId: agent?.session?.header?.id,
            agentId,
          });
          log(config, {
            ev: "exposure-error",
            mode: config.mode,
            operationId: result.operation_id,
            count: authoritativeRenderedIds.length,
            errorName: typeof error?.name === "string" ? error.name : "Error",
          });
        }
      }
      return activeDownstream;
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
    if (typeof sessionId === "string") injectionSessions.delete(sessionId);
    if (pendingExposures.size > 0) void flushExposures();
    void settle(session?.agent ?? null, "session-disposed");
  });

  ctx.on("agent/disposed", ({ agent } = {}) => {
    // 释放按 agent 累积的状态，避免长跑进程无限增长。
    const agentId = agent?.id ?? "global";
    currentTurn.delete(agentId);
    lastPrompt.delete(agentId);
    sessionSteers.delete(agentId);
    injectionSessions.delete(agentId);
    for (const key of [...stats.keys()]) {
      if (key.startsWith(`${agentId}:`)) stats.delete(key);
    }
  });
}

export { apply, inject, name };
export const __testing = { textOf, mergeConfig, isSubagent, describeError, loadAllowlist, hasStandaloneIdentifier };
