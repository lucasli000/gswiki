/**
 * GS Wiki Memory Service Protocol (MSP) client.
 *
 * 任何 Agent Harness 都能用这个文件接入 GS Wiki：
 *
 *   import { GSWiki } from "./gswiki_msp.ts";
 *   const wiki = new GSWiki("my-harness");
 *   const ctx = await wiki.context("处理订单异常");
 *   console.log(ctx.injection);
 *
 * 零运行时依赖，复制即用。协议说明见 docs/MSP.md。
 */

export const PROTOCOL = "msp/1";
const DEFAULT_URL = "http://127.0.0.1:18092";

/**
 * Minimal ambient view of the Node globals this file uses.
 *
 * Declared locally so the SDK compiles in a project without `@types/node`; a
 * project that has them simply shadows this declaration.
 */
declare const process: { env?: Record<string, string | undefined> } | undefined;

/** The subset of the Node modules the token lookup needs. */
interface NodeModules {
  readFileSync: (path: string, encoding: string) => string;
  homedir: () => string;
  join: (...parts: string[]) => string;
}

export class GSWikiError extends Error {
  readonly code: string;
  readonly status: number;

  constructor(code: string, message: string, status = 0) {
    super(`${code}: ${message}`);
    this.name = "GSWikiError";
    this.code = code;
    this.status = status;
  }
}

export interface MspResult {
  event: string;
  should_inject?: boolean;
  injection?: string;
  hits?: unknown[];
  due?: unknown[];
  memory_kind?: string | null;
  captured_id?: string | null;
  queued?: boolean;
  feedback_id?: string | null;
  flushed?: number;
  promoted?: string[];
  elapsed_ms?: number;
  operation_id?: string;
  decision_id?: string | null;
  rank_state_epoch?: number | null;
  memory_scope?: Record<string, unknown> | null;
  rendered_ids?: string[];
  inserted?: number;
  duplicate?: number;
  ignored_unrendered?: number;
}

export interface GSWikiOptions {
  /** 服务地址，默认读 GSWIKI_URL，再退回 127.0.0.1:18092。 */
  url?: string;
  /** 写权限凭据，默认读 GSWIKI_AUTH_TOKEN，再读数据根下的 owner.token。 */
  token?: string;
  /** 单次请求超时毫秒数。取上下文要快。 */
  timeoutMs?: number;
  sessionId?: string;
  agentId?: string;
}

/**
 * Find the local owner credential.
 *
 * The lookup is lazy and the Node modules are imported dynamically, so this file
 * also works in a browser or an edge runtime where `node:fs` does not exist.
 */
async function discoverToken(): Promise<string> {
  const explicit = (process?.env?.GSWIKI_AUTH_TOKEN ?? "").trim();
  if (explicit) return explicit;
  try {
    // The specifier is cast to `string` so a TypeScript project without Node types
    // still compiles; at runtime the import is a normal Node dynamic import.
    const [fs, os, path] = await Promise.all([
      import("node:fs" as string),
      import("node:os" as string),
      import("node:path" as string),
    ]);
    const modules = {
      readFileSync: (fs as NodeModules).readFileSync,
      homedir: (os as NodeModules).homedir,
      join: (path as NodeModules).join,
    };
    const root = process?.env?.GSWIKI_ROOT ?? modules.join(modules.homedir(), ".gswiki", "data");
    return modules.readFileSync(modules.join(root, "owner.token"), "utf8").trim();
  } catch {
    // No Node runtime or no token file: the caller can still pass a token explicitly.
    return "";
  }
}

export class GSWiki {
  readonly harness: string;
  readonly url: string;
  readonly timeoutMs: number;
  sessionId?: string;
  agentId?: string;

  private readonly explicitToken?: string;
  private resolvedToken?: string;
  private tokenPromise?: Promise<string>;
  private readonly autoOccurredAtByEventId = new Map<string, string>();

  constructor(harness: string, options: GSWikiOptions = {}) {
    this.harness = harness;
    this.url = (options.url ?? process?.env?.GSWIKI_URL ?? DEFAULT_URL).replace(/\/+$/, "");
    this.explicitToken = options.token;
    this.timeoutMs = options.timeoutMs ?? 5000;
    this.sessionId = options.sessionId;
    this.agentId = options.agentId;
  }

  withSession(sessionId: string): this {
    this.sessionId = sessionId;
    return this;
  }

  withAgent(agentId: string): this {
    this.agentId = agentId;
    return this;
  }

  /** The credential in use: an explicit one, otherwise the discovered local owner token. */
  async token(): Promise<string> {
    if (this.explicitToken !== undefined) return this.explicitToken.trim();
    if (this.resolvedToken !== undefined) return this.resolvedToken;
    this.tokenPromise ??= discoverToken().then((value) => {
      this.resolvedToken = value;
      return value;
    });
    return this.tokenPromise;
  }

  /** 服务端协议描述，用于确认版本与事件一致。 */
  async protocol(): Promise<Record<string, unknown>> {
    return this.request("GET", "/api/v1/msp/protocol");
  }

  /** 发送一条事件，返回 result。 */
  async send(
    event: string,
    payload: Record<string, unknown> = {},
    overrides: { sessionId?: string; agentId?: string } = {},
  ): Promise<MspResult> {
    const envelope = {
      protocol: PROTOCOL,
      harness: this.harness,
      session_id: overrides.sessionId ?? this.sessionId ?? null,
      agent_id: overrides.agentId ?? this.agentId ?? null,
      event,
      payload,
    };
    const body = await this.request("POST", "/api/v1/msp", envelope);
    return (body.result ?? {}) as MspResult;
  }

  /**
   * 取注入上下文。injection 可以直接放进 prompt。
   * exclude 传同一会话最近注入过的 id（建议滚动集上限 memoryLimit*3）：
   * 检索对重复 query 无状态，排除后让位次优候选，避免逐轮重复注入。
   */
  async context(
    prompt: string,
    options: {
      maxChars?: number;
      memoryLimit?: number;
      dueLimit?: number;
      allowlist?: string[];
      exclude?: string[];
      memoryScope?: Record<string, unknown> | null;
    } = {},
  ): Promise<MspResult> {
    const payload: Record<string, unknown> = {
      prompt,
      max_chars: options.maxChars ?? 1200,
      memory_limit: options.memoryLimit ?? 3,
      due_limit: options.dueLimit ?? 2,
    };
    if (options.allowlist) payload.allowlist = options.allowlist;
    if (options.exclude) payload.exclude = options.exclude;
    if (options.memoryScope != null) payload.memory_scope = options.memoryScope;
    return this.send("context.request", payload);
  }

  /** 记录最终渲染内容的曝光反馈（memory.access）。 */
  exposed(input: Record<string, unknown>): Promise<MspResult> {
    return this.send("memory.access", { ...input, action: "exposed" });
  }

  /** 记录对象被主动打开（memory.access）。 */
  opened(input: Record<string, unknown>): Promise<MspResult> {
    return this.send("memory.access", { ...input, action: "opened" });
  }

  /** 记录经验被实际采纳应用（memory.access）。 */
  applied(input: Record<string, unknown>): Promise<MspResult> {
    return this.send("memory.access", { ...input, action: "applied" });
  }

  /** 记一次成功做法。 */
  success(task: string, action: string, result: string): Promise<MspResult> {
    return this.send("signal.success", { task, action, result });
  }

  /** 记一次失败教训。correction 是用户给出的正确做法。 */
  failure(
    task: string,
    action: string,
    result: string,
    correction?: string,
  ): Promise<MspResult> {
    const payload: Record<string, unknown> = { task, action, result };
    if (correction) payload.correction = correction;
    return this.send("signal.failure", payload);
  }

  /** 记一次用户纠正。 */
  corrected(
    task: string,
    action: string,
    result: string,
    correction: string,
  ): Promise<MspResult> {
    return this.send("signal.corrected", { task, action, result, correction });
  }

  /** 记录用户反馈。 */
  feedback(
    content: string,
    rating = 0,
    feedbackType = "general",
  ): Promise<MspResult> {
    return this.send("signal.feedback", {
      content,
      rating,
      feedback_type: feedbackType,
    });
  }

  /**
   * 会话结束：把暂存区结算成知识对象。
   *
   * 这一步必须调用，否则记住的观察停在暂存区，永远不会被检索到。
   */
  endSession(): Promise<MspResult> {
    return this.send("lifecycle.end", {});
  }

  /**
   * 复习一条记忆；传固定 eventId + occurredAt 时重投请求体保持一致。
   * 只传 eventId 时，客户端在实例内有界缓存（最多 512 条，淘汰最旧项）首次自动生成的
   * occurredAt，后续同一 eventId 复用该值，保证重投 JSON body 逐字节一致。
   */
  async review(
    knowledgeId: string,
    quality: number,
    options: {
      memoryScope?: Record<string, unknown> | null;
      eventId?: string;
      occurredAt?: string;
      importance?: number;
      harnessId?: string;
    } = {},
  ): Promise<Record<string, unknown>> {
    const scope = options.memoryScope ?? undefined;
    const scopeHarness =
      scope && scope.scope_type === "harness" && typeof scope.scope_id === "string"
        ? scope.scope_id
        : undefined;
    const body: Record<string, unknown> = {
      quality,
      harness_id: options.harnessId ?? scopeHarness ?? "sdk",
    };
    if (options.importance !== undefined) body.importance = options.importance;
    if (scope) body.memory_scope = scope;
    if (options.eventId) {
      body.event_id = options.eventId;
      if (options.occurredAt !== undefined) {
        body.occurred_at = options.occurredAt;
      } else {
        let occurredAt = this.autoOccurredAtByEventId.get(options.eventId);
        if (occurredAt === undefined) {
          occurredAt = new Date().toISOString();
          if (this.autoOccurredAtByEventId.size >= 512) {
            const oldest = this.autoOccurredAtByEventId.keys().next().value;
            if (oldest !== undefined) this.autoOccurredAtByEventId.delete(oldest);
          }
          this.autoOccurredAtByEventId.set(options.eventId, occurredAt);
        }
        body.occurred_at = occurredAt;
      }
    }
    return this.request(
      "POST",
      `/api/v1/memory/${encodeURIComponent(knowledgeId)}/review`,
      body,
    );
  }

  private async request(
    method: string,
    path: string,
    body?: unknown,
  ): Promise<Record<string, unknown>> {
    const headers: Record<string, string> = { Accept: "application/json" };
    if (body !== undefined) headers["Content-Type"] = "application/json";
    const token = await this.token();
    if (token) headers.Authorization = `Bearer ${token}`;
    const response = await fetch(`${this.url}${path}`, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(this.timeoutMs),
    });
    const text = await response.text();
    let parsed: Record<string, unknown> = {};
    try {
      parsed = text ? JSON.parse(text) : {};
    } catch {
      parsed = {};
    }
    if (!response.ok) {
      const raw =
        typeof parsed.error === "string" ? parsed.error : text || response.statusText;
      const match = /^([A-Z]+):\s*(.*)$/s.exec(raw);
      throw new GSWikiError(
        match ? match[1] : "EHTTP",
        match ? match[2] : raw,
        response.status,
      );
    }
    return parsed;
  }
}
