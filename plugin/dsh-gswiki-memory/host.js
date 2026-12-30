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
 *  5. tools/pre-execute   → /api/v1/guard/check 行动前确定性免疫（deny/ask/warn）
 *     tools/post-execute  → trajectory.report   脱敏工具轨迹批量上报（M5 学习数据）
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
    // true = 请求服务端四池场景校准召回（context.request scene_recall=true）；
    // false = 即时退回 legacy SearchService 注入路径（配置热切换即可回退，无需回滚二进制）。
    sceneRecall: false,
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
  guard: {
    enabled: true,
    // 实测服务端 P95 <1ms；300ms 用于吸收宿主事件循环偶发抖动，减少误 failOpen 漏过红线；
    // 服务真正宕机/超时时仍按 failOpenOnTimeout 处理，不卡死工具调用。
    timeoutMs: 300,
    // 非本地红线在服务端超时/宕机时不卡死 Agent。
    failOpenOnTimeout: true,
    // 默认空数组保证零误伤（CI smoke / 良性命令绝不误拦）；
    // 操作员可显式配置极窄红线，例如：
    // { toolPattern: "bash", commandIncludes: ["rm -rf / --no-preserve-root"], action: "deny", reason: "root wipe blocked" }
    hardRedlines: [],
  },
  trajectory: {
    enabled: true,
    batchSize: 20,
    flushIntervalMs: 30000,
    maxQueue: 500,
  },
};

function mergeConfig(raw = {}) {
  const config = { ...DEFAULTS, ...raw };
  for (const section of ["inject", "review", "deposit", "signal", "guard", "trajectory"]) {
    config[section] = { ...DEFAULTS[section], ...(raw[section] ?? {}) };
  }
  if (typeof config.guard.enabled !== "boolean") config.guard.enabled = DEFAULTS.guard.enabled;
  // 最小允许 20ms；用户显式传入 >=20ms 的值原样尊重，非法或过小值回退默认 300ms。
  if (!Number.isFinite(config.guard.timeoutMs) || config.guard.timeoutMs < 20) {
    config.guard.timeoutMs = DEFAULTS.guard.timeoutMs;
  }
  if (typeof config.guard.failOpenOnTimeout !== "boolean") {
    config.guard.failOpenOnTimeout = DEFAULTS.guard.failOpenOnTimeout;
  }
  config.guard.hardRedlines = Array.isArray(config.guard.hardRedlines)
    ? config.guard.hardRedlines.filter((rule) => rule && typeof rule === "object" && !Array.isArray(rule))
    : [];

  if (typeof config.trajectory.enabled !== "boolean") config.trajectory.enabled = DEFAULTS.trajectory.enabled;
  if (!Number.isInteger(config.trajectory.batchSize) || config.trajectory.batchSize < 1) {
    config.trajectory.batchSize = DEFAULTS.trajectory.batchSize;
  }
  if (!Number.isFinite(config.trajectory.flushIntervalMs) || config.trajectory.flushIntervalMs < 0) {
    config.trajectory.flushIntervalMs = DEFAULTS.trajectory.flushIntervalMs;
  }
  if (!Number.isInteger(config.trajectory.maxQueue) || config.trajectory.maxQueue < 1) {
    config.trajectory.maxQueue = DEFAULTS.trajectory.maxQueue;
  }
  if (typeof config.inject.sceneRecall !== "boolean") {
    config.inject.sceneRecall = DEFAULTS.inject.sceneRecall;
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

// 发送给 Guard 与轨迹管线的参数先剔除敏感键，绝不把凭据带上网络或写进日志。
const PLUGIN_SENSITIVE_KEY_RE = /token|secret|password|authorization|cookie|key/i;

function sanitizeToolArgs(value, maxStringChars = 2000, depth = 0, seen = new WeakSet()) {
  if (value == null) return value ?? {};
  if (typeof value === "string") return value.slice(0, maxStringChars);
  if (typeof value === "number" || typeof value === "boolean") return value;
  if (typeof value !== "object") return undefined;
  if (depth >= 6) return "[truncated-depth]";
  if (seen.has(value)) return "[circular]";
  seen.add(value);
  try {
    if (Array.isArray(value)) {
      return value
        .slice(0, 50)
        .map((item) => sanitizeToolArgs(item, maxStringChars, depth + 1, seen))
        .filter((item) => item !== undefined);
    }
    const out = {};
    for (const [key, val] of Object.entries(value)) {
      if (PLUGIN_SENSITIVE_KEY_RE.test(key)) continue;
      const cleaned = sanitizeToolArgs(val, maxStringChars, depth + 1, seen);
      if (cleaned !== undefined) out[key] = cleaned;
    }
    return out;
  } finally {
    seen.delete(value);
  }
}

// [修改内容→影响范围→验证方式] 新增 Guard 参数分级裁剪与字节预算收敛；仅影响发往 /guard/check 的 args
//（本地红线仍匹配原始 rawArgs、轨迹上报仍用 sanitizeToolArgs，HTTP 发送前仍剔除敏感键）；由 guard.test.mjs 验证。
const GUARD_COMMAND_MAX_CHARS = 12000;
const GUARD_OTHER_MAX_CHARS = 2000;
const GUARD_TRUNCATED_MARK = "…[truncated]";
const GUARD_DEPTH_LIMIT = 6;
const GUARD_ARRAY_MAX_ITEMS = 100;
// args 自身预算 48KB，给 tool_name/session_id/param_sources 留出余量，确保完整 body 严格 < 64KB。
const GUARD_ARGS_BUDGET_BYTES = 48 * 1024;
const GUARD_BODY_MAX_BYTES = 64 * 1024;
const GUARD_OMIT = Symbol("guard-omit");
const GUARD_ARGS_TIERS = [
  { otherChars: GUARD_OTHER_MAX_CHARS, commandChars: GUARD_COMMAND_MAX_CHARS, withMarker: true },
  { otherChars: 256, commandChars: GUARD_COMMAND_MAX_CHARS, withMarker: false },
  { otherChars: 32, commandChars: GUARD_COMMAND_MAX_CHARS, withMarker: false },
  { otherChars: 0, commandChars: GUARD_COMMAND_MAX_CHARS, withMarker: false },
];

function isGuardCommandKey(key) {
  if (typeof key !== "string") return false;
  const lower = key.toLowerCase();
  return lower === "command" || lower === "sql";
}

// 用 defineProperty 写入 "__proto__" 等键时保持普通对象原型不被篡改，且保留所有顶层字段名。
function defineEnumerableKey(target, key, value) {
  Object.defineProperty(target, key, { value, enumerable: true, writable: true, configurable: true });
}

function sanitizeGuardValue(value, keyName, depth, ancestors, limits) {
  if (value === null) return null;
  if (typeof value === "string") {
    const isCommand = isGuardCommandKey(keyName);
    const maxChars = isCommand ? limits.commandChars : limits.otherChars;
    if (value.length <= maxChars) return value;
    if (maxChars <= 0) return "";
    // command/sql 始终带固定截断标记；非 command/sql 仅在预算二次压缩档省略标记以省字节。
    return isCommand || limits.withMarker
      ? value.slice(0, maxChars) + GUARD_TRUNCATED_MARK
      : value.slice(0, maxChars);
  }
  if (typeof value === "number") return Number.isFinite(value) ? value : null;
  if (typeof value === "boolean") return value;
  if (typeof value === "bigint") return String(value);
  if (typeof value !== "object") return GUARD_OMIT; // undefined / function / symbol

  if (ancestors.has(value)) return "[circular]";
  if (depth > GUARD_DEPTH_LIMIT) return "[depth-limited]";

  ancestors.add(value);
  try {
    if (Array.isArray(value)) {
      const out = [];
      const count = Math.min(value.length, GUARD_ARRAY_MAX_ITEMS);
      for (let i = 0; i < count; i += 1) {
        let item;
        try {
          item = value[i];
        } catch {
          item = undefined;
        }
        const cleaned = sanitizeGuardValue(item, "", depth + 1, ancestors, limits);
        out.push(cleaned === GUARD_OMIT ? null : cleaned);
      }
      if (value.length > GUARD_ARRAY_MAX_ITEMS) out.push("[truncated]");
      return out;
    }
    const out = {};
    for (const key of Object.keys(value)) {
      let raw;
      try {
        raw = value[key];
      } catch {
        continue; // getter 抛错不影响 Guard 检查其余参数
      }
      const cleaned = sanitizeGuardValue(raw, key, depth + 1, ancestors, limits);
      if (cleaned !== GUARD_OMIT) defineEnumerableKey(out, key, cleaned);
    }
    return out;
  } finally {
    // 只记录当前祖先链：分支结束后移除，允许共享子对象在不同分支重复出现。
    ancestors.delete(value);
  }
}

function compressNonCommandStrings(value, limit, keyName = "") {
  if (typeof value === "string") return isGuardCommandKey(keyName) ? value : value.slice(0, limit);
  if (Array.isArray(value)) return value.map((item) => compressNonCommandStrings(item, limit, ""));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, val] of Object.entries(value)) {
      defineEnumerableKey(out, key, compressNonCommandStrings(val, limit, key));
    }
    return out;
  }
  return value;
}

/** 按字节预算收敛纯 JSON 值：优先保留 command/sql 与靠前的顶层键名，保证序列化后 <= budgetBytes。 */
function fitJsonByteBudget(value, budgetBytes) {
  const serialized = JSON.stringify(value) ?? "null";
  if (Buffer.byteLength(serialized, "utf8") <= budgetBytes) return value;
  if (typeof value === "string") {
    let lo = 0;
    let hi = value.length;
    while (lo < hi) {
      const mid = Math.ceil((lo + hi) / 2);
      if (Buffer.byteLength(JSON.stringify(value.slice(0, mid)), "utf8") <= budgetBytes) lo = mid;
      else hi = mid - 1;
    }
    return value.slice(0, lo);
  }
  if (!value || typeof value !== "object") return null;
  if (Array.isArray(value)) {
    const out = [];
    for (const item of value) {
      out.push(item);
      if (Buffer.byteLength(JSON.stringify(out), "utf8") > budgetBytes) out.pop();
    }
    return out;
  }
  const entries = Object.entries(value);
  entries.sort(([a], [b]) => Number(isGuardCommandKey(b)) - Number(isGuardCommandKey(a)));
  const out = {};
  for (const [key, val] of entries) {
    defineEnumerableKey(out, key, val);
    if (Buffer.byteLength(JSON.stringify(out), "utf8") > budgetBytes) delete out[key];
  }
  return out;
}

/**
 * Guard 专用参数裁剪（纯函数，返回可安全 JSON.stringify 的新结构）：
 * - 普通对象保留所有顶层字段名；键名 command/sql（不区分大小写）保留前 12,000 字符，其余字符串保留前 2,000 字符，
 *   被截断时追加 `…[truncated]`（总长分别 <=12,012 / <=2,012，均低于 12,020 / 2,020 上限）；
 * - 深度上限 6 层（超出返回 "[depth-limited]"），数组保留前 100 项（超出补 "[truncated]"）；
 * - 祖先链循环引用返回 "[circular]"，bigint 转字符串，function/symbol/undefined 在对象中省略、数组中置 null；
 * - args 非普通对象时同样返回安全 JSON 值；序列化字节预算超过 48KB 时逐级压缩非 command/sql 字符串收敛。
 */
function sanitizeGuardArgsForCheck(toolName, args) {
  void toolName; // 保留工具名入参供后续按工具扩展；当前分级依据参数键名。
  let last = null;
  for (const tier of GUARD_ARGS_TIERS) {
    const raw = sanitizeGuardValue(args, "", 0, new WeakSet(), tier);
    const cleaned = raw === GUARD_OMIT ? null : raw;
    last = cleaned;
    if (Buffer.byteLength(JSON.stringify(cleaned), "utf8") < GUARD_ARGS_BUDGET_BYTES) {
      return cleaned;
    }
  }
  return fitJsonByteBudget(last, GUARD_ARGS_BUDGET_BYTES - 1);
}

/** 对已清洗的 JSON 树剔除敏感键（输入无环且深度有限）；与原有网络发送边界保持一致。 */
function stripGuardSensitiveKeys(value) {
  if (Array.isArray(value)) return value.map(stripGuardSensitiveKeys);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, val] of Object.entries(value)) {
      if (PLUGIN_SENSITIVE_KEY_RE.test(key)) continue;
      defineEnumerableKey(out, key, stripGuardSensitiveKeys(val));
    }
    return out;
  }
  return value;
}

/** 组装 /guard/check 请求体：正常路径一次序列化；超过 64KB 时逐级压缩并做字节硬预算兜底（严格 < 64KB）。 */
function buildGuardBody(payload) {
  const fits = (body) => Buffer.byteLength(body, "utf8") < GUARD_BODY_MAX_BYTES;
  let body = JSON.stringify(payload);
  if (fits(body)) return body;
  for (const limit of [256, 32, 0]) {
    body = JSON.stringify({ ...payload, args: compressNonCommandStrings(payload.args, limit) });
    if (fits(body)) return body;
  }
  const envelopeBytes = Buffer.byteLength(
    JSON.stringify({ ...payload, args: undefined, param_sources: undefined }),
    "utf8",
  );
  const argsBudget = Math.max(256, GUARD_BODY_MAX_BYTES - envelopeBytes - 4096);
  const compact = { ...payload, args: fitJsonByteBudget(payload.args, argsBudget) };
  if (compact.param_sources !== undefined) {
    compact.param_sources = fitJsonByteBudget(compressNonCommandStrings(payload.param_sources, 128), 2048);
  }
  body = JSON.stringify(compact);
  if (fits(body)) return body;
  return JSON.stringify({
    tool_name: String(payload.tool_name ?? "").slice(0, 200),
    args: fitJsonByteBudget(payload.args, GUARD_BODY_MAX_BYTES - 1024),
    session_id: payload.session_id == null ? null : String(payload.session_id).slice(0, 200),
  });
}

function wildcardPatternToRegExp(pattern) {
  const escaped = String(pattern)
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, "[\\s\\S]*")
    .replace(/\?/g, "[\\s\\S]");
  return new RegExp(`^${escaped}$`);
}

function matchToolPatternLocal(pattern, toolName) {
  const pat = String(pattern ?? "*");
  if (!pat.includes("*") && !pat.includes("?")) return pat === toolName;
  return wildcardPatternToRegExp(pat).test(toolName);
}

function getPathValue(obj, path) {
  let cur = obj;
  for (const seg of String(path).split(".")) {
    if (!cur || typeof cur !== "object") return undefined;
    cur = cur[seg];
  }
  return cur;
}

/** 本地同步硬红线匹配：toolPattern（精确或 glob）+ commandIncludes（AND）+ paramEquals（AND）。 */
function matchLocalHardRedline(hardRedlines, toolName, args) {
  if (!Array.isArray(hardRedlines) || hardRedlines.length === 0) return null;
  for (const rule of hardRedlines) {
    const pattern = rule.toolPattern ?? "*";
    if (!matchToolPatternLocal(pattern, toolName)) continue;
    if (Array.isArray(rule.commandIncludes) && rule.commandIncludes.length > 0) {
      const command =
        typeof args?.command === "string"
          ? args.command
          : typeof args?.cmd === "string"
            ? args.cmd
            : "";
      const allIncluded = rule.commandIncludes.every(
        (needle) => typeof needle === "string" && command.includes(needle),
      );
      if (!allIncluded) continue;
    }
    if (rule.paramEquals && typeof rule.paramEquals === "object" && !Array.isArray(rule.paramEquals)) {
      const entries = Object.entries(rule.paramEquals);
      const allEqual = entries.every(([key, expected]) => getPathValue(args, key) === expected);
      if (!allEqual) continue;
    }
    const action = ["deny", "ask", "warn"].includes(rule.action) ? rule.action : "deny";
    const reason =
      typeof rule.reason === "string" && rule.reason.trim()
        ? rule.reason
        : `Local hard redline matched (${pattern})`;
    return { action, reason };
  }
  return null;
}

function formatGuardReason(decision) {
  const base =
    typeof decision?.reason === "string" && decision.reason.trim()
      ? decision.reason
      : "Guard decision";
  const hint =
    typeof decision?.fallback_hint === "string" && decision.fallback_hint.trim()
      ? ` 建议: ${decision.fallback_hint}`
      : "";
  return `${base}${hint}`;
}

function buildGuardNoticeMessage(text) {
  return {
    id: randomUUID(),
    role: "user",
    content: [{ type: "text", text: String(text ?? "").slice(0, 500) }],
    source: { kind: "gswiki-memory-guard" },
  };
}

/** 调用 HTTP `/api/v1/guard/check`：AbortController + 兜底定时器（unref + finally 清理），超时必触发。 */
async function sendGuardCheck(config, payload) {
  const token = readOwnerToken(config);
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  const timeoutMs = Math.max(1, Number(config.guard.timeoutMs) || 300);
  const controller = new AbortController();
  const timer = setTimeout(() => {
    controller.abort(new Error(`guard check timed out after ${timeoutMs}ms`));
  }, timeoutMs);
  timer.unref?.();
  try {
    const response = await fetch(`${config.url.replace(/\/$/, "")}/api/v1/guard/check`, {
      method: "POST",
      headers,
      body: buildGuardBody(payload),
      signal: controller.signal,
    });
    if (!response.ok) {
      // 不回读响应正文进错误消息，避免对端回显参数进入日志。
      throw new Error(`gswiki guard check HTTP ${response.status}`);
    }
    return await response.json();
  } finally {
    clearTimeout(timer);
  }
}

function apply(ctx, rawConfig = {}) {
  const config = mergeConfig(rawConfig);
  if (!config.enabled || config.mode === "off") return;

  log(config, {
    ev: "loaded",
    mode: config.mode,
    url: config.url,
    guardTimeoutMs: config.guard.timeoutMs,
    sceneRecall: config.inject.sceneRecall,
  });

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
          scene_recall: config.inject.sceneRecall === true,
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
          scene: result?.data?.scene_recall?.scene ?? undefined,
          route: result?.data?.scene_recall?.route ?? undefined,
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
        scene: result?.data?.scene_recall?.scene ?? undefined,
        route: result?.data?.scene_recall?.route ?? undefined,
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

  // ── 1b. Pre-Action Guard（行动前免疫，子代理同样受保护） ──────────────
  ctx.on("tools/pre-execute", async (exec, next) => {
    if (!config.guard.enabled) return next();
    let localHit = null;
    let decision = null;
    try {
      const toolName = String(exec?.name ?? "");
      const rawArgs = exec?.args ?? exec?.arguments ?? exec?.input ?? exec?.params ?? {};
      localHit = matchLocalHardRedline(config.guard.hardRedlines, toolName, rawArgs);
      if (localHit && (localHit.action === "deny" || localHit.action === "ask")) {
        return { kind: localHit.action, reason: localHit.reason };
      }
      const payload = {
        tool_name: toolName,
        args: stripGuardSensitiveKeys(sanitizeGuardArgsForCheck(toolName, rawArgs) ?? {}),
        session_id: exec?.agent?.session?.header?.id ?? null,
      };
      if (
        exec?.param_sources &&
        typeof exec.param_sources === "object" &&
        !Array.isArray(exec.param_sources)
      ) {
        payload.param_sources = { ...exec.param_sources };
      }
      decision = await sendGuardCheck(config, payload);
    } catch (error) {
      // 只记录工具名与错误类型，绝不落敏感参数。
      log(config, {
        ev: "guard-error",
        tool: String(exec?.name ?? "").slice(0, 120),
        errorName: typeof error?.name === "string" ? error.name : "Error",
        detail: typeof error?.message === "string" ? error.message.slice(0, 120) : "guard error",
      });
      if (config.guard.failOpenOnTimeout !== false) return next();
      return { kind: "deny", reason: "Guard service unavailable" };
    }

    // next() 统一放在 try/catch 之外调用，杜绝下游异常被误判为 Guard 故障后重放 next()。
    const action = decision?.action;
    if (action === "deny") {
      return { kind: "deny", reason: formatGuardReason(decision) };
    }
    if (action === "ask") {
      return { kind: "ask", reason: formatGuardReason(decision) };
    }
    if (localHit?.action === "warn" || action === "warn") {
      if (typeof exec?.agent?.inject === "function") {
        try {
          const text = decision?.action === "warn" ? formatGuardReason(decision) : localHit.reason;
          exec.agent.inject(buildGuardNoticeMessage(text));
        } catch {
          // 注入告警失败不影响工具放行。
        }
      }
    }
    return next();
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

  // ── 2b. 工具后脱敏轨迹队列（为 M5 学习管线供数据） ────────────────────
  const trajectoryQueue = [];
  const inflightTrajectory = new Set();
  let trajectoryDropped = 0;
  let trajectoryTimer = null;

  const sendTrajectoryBatch = (events) => {
    const task = (async () => {
      try {
        await sendEvent(
          config,
          "trajectory.report",
          { events },
          { sessionId: events[0]?.session_id ?? undefined, agentId: null },
          Math.min(config.requestTimeoutMs, 2000),
        );
      } catch (error) {
        log(config, {
          ev: "trajectory-error",
          count: events.length,
          errorName: typeof error?.name === "string" ? error.name : "Error",
        });
      }
    })();
    inflightTrajectory.add(task);
    void task.finally(() => inflightTrajectory.delete(task));
    return task;
  };

  const flushTrajectories = async ({ drainAll = false } = {}) => {
    const sent = [];
    if (drainAll) {
      const chunkSize = Math.max(1, Math.min(500, config.trajectory.batchSize));
      while (trajectoryQueue.length > 0) {
        const batch = trajectoryQueue.splice(0, chunkSize);
        sent.push(sendTrajectoryBatch(batch));
      }
      if (trajectoryDropped > 0 || sent.length > 0) {
        log(config, { ev: "trajectory-flush", count: sent.length, dropped: trajectoryDropped });
      }
      await Promise.allSettled([...inflightTrajectory, ...sent]);
      return;
    }
    while (trajectoryQueue.length >= config.trajectory.batchSize) {
      const batch = trajectoryQueue.splice(0, config.trajectory.batchSize);
      sent.push(sendTrajectoryBatch(batch));
    }
  };

  const enqueueTrajectory = (item) => {
    trajectoryQueue.push(item);
    while (trajectoryQueue.length > config.trajectory.maxQueue) {
      trajectoryQueue.shift();
      trajectoryDropped += 1;
    }
    if (trajectoryQueue.length >= config.trajectory.batchSize) {
      void flushTrajectories().catch(() => {});
    }
  };

  if (config.trajectory.enabled && config.trajectory.flushIntervalMs > 0) {
    trajectoryTimer = setInterval(() => {
      void flushTrajectories().catch(() => {});
    }, config.trajectory.flushIntervalMs);
    // unref 保证长跑桥定时器绝不阻塞 Node 进程自然退出；dispose 时再显式 clearInterval。
    trajectoryTimer.unref?.();
  }

  ctx.on("dispose", () => {
    if (trajectoryTimer) {
      clearInterval(trajectoryTimer);
      trajectoryTimer = null;
    }
    if (config.trajectory.enabled) {
      void flushTrajectories({ drainAll: true }).catch(() => {});
    }
  });

  // ── 3. 结算 ────────────────────────────────────────────────────────
  // 观察只有被结算成知识对象才会进入检索。没有这一步，记忆永远停在暂存区。
  const settle = async (agent, reason) => {
    try {
      if (config.trajectory.enabled && (trajectoryQueue.length > 0 || inflightTrajectory.size > 0)) {
        await flushTrajectories({ drainAll: true });
      }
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
    const startedAt = Date.now();
    const downstream = await next();
    try {
      const agentId = exec?.agent?.id ?? "global";
      const stat = statOf(exec?.agent, currentTurn.get(agentId) ?? 0);
      stat.calls += 1;
      if (CAPTURE_TOOLS.test(exec?.name ?? "")) stat.captured = true;
    } catch {
      // Ignore telemetry failures.
    }
    try {
      if (config.trajectory.enabled) {
        const rawArgs = exec?.args ?? exec?.arguments ?? exec?.input ?? exec?.params ?? {};
        enqueueTrajectory({
          event_id: randomUUID(),
          tool_name: String(exec?.name ?? "").slice(0, 200),
          safe_params: sanitizeToolArgs(rawArgs, 512) ?? {},
          // 未经外部独立核实的成功一律标 external_verified: false，绝不冒充已验证。
          outcome: downstream?.isError || downstream?.kind === "block" ? "failure" : "success",
          external_verified: false,
          duration_ms: Math.max(0, Date.now() - startedAt),
          session_id: exec?.agent?.session?.header?.id ?? null,
        });
      }
    } catch {
      // 轨迹采集失败绝不影响工具返回。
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
export const __testing = {
  textOf,
  mergeConfig,
  isSubagent,
  describeError,
  loadAllowlist,
  hasStandaloneIdentifier,
  matchLocalHardRedline,
  sanitizeToolArgs,
  sanitizeGuardArgsForCheck,
  DEFAULTS,
};
