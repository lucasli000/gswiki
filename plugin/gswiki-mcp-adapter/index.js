#!/usr/bin/env node
/**
 * GS Wiki MCP stdio adapter.
 *
 * Why this exists rather than pointing DSH at `gswiki mcp` directly:
 *
 * `gswiki mcp` opens the database itself. DSH would start one process per
 * registered server name, so three servers mean three processes writing to one
 * SQLite file. WAL allows concurrent readers but only one writer, and a
 * read-then-write upgrade loses immediately with SQLITE_BUSY_SNAPSHOT, which no
 * busy timeout can wait out. Measured: six concurrent `gswiki mcp` searches
 * returned "database is locked" for four of them.
 *
 * The HTTP service already solves this: one process, a writer mutex and a reader
 * pool. This adapter keeps that single owner and only translates transport, so
 * the tool surface stays GS Wiki's own — it lists what the service advertises
 * instead of keeping a second copy of the schemas.
 *
 * Framing: MCP stdio is newline-delimited JSON. Content-Length framing (the LSP
 * convention) is NOT what clients send, and an adapter built on it silently
 * fails under DSH.
 *
 * Failure semantics (v2): every request has a timeout; startup is a bounded
 * health poll rather than a fixed sleep; a failed start is not cached forever, so
 * the next call retries; and a child that exits or fails to spawn produces a
 * concrete error instead of silence.
 *
 * Environment:
 *   GSWIKI_URL                  base URL, default http://127.0.0.1:18092
 *   GSWIKI_HARNESS (implied)        sets X-GSWIKI-HARNESS header
 *   GSWIKI_MCP_SURFACE              optional surface hint forwarded as X-GSWIKI-MCP-Surface header
 *   GSWIKI_AUTH_TOKEN           optional bearer token for mutating calls
 *   GSWIKI_BIN                  binary used to start the service on demand
 *   GSWIKI_ROOT                 data root passed to `up`
 *   GSWIKI_PORT                 port passed to `up`
 *   GSWIKI_REQUEST_TIMEOUT_MS   per-request timeout, default 30000
 *   GSWIKI_CALL_TIMEOUT_MS      timeout for tools/call, default 120000
 *   GSWIKI_START_TIMEOUT_MS     bounded startup poll, default 15000
 *   GSWIKI_START_COOLDOWN_MS    minimum gap between start attempts, default 5000
 */

import process from "node:process";
import { spawn } from "node:child_process";
import { pathToFileURL } from "node:url";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function config() {
  return {
    base: (process.env.GSWIKI_URL || "http://127.0.0.1:18092").replace(/\/+$/, ""),
    token: process.env.GSWIKI_AUTH_TOKEN || "",
    harness: process.env.GSWIKI_HARNESS || "dsh",
    surface: process.env.GSWIKI_MCP_SURFACE || "",
    bin: process.env.GSWIKI_BIN || "",
    root: process.env.GSWIKI_ROOT || `${process.env.HOME}/.gswiki/data`,
    port: process.env.GSWIKI_PORT || "18092",
    requestTimeoutMs: Number(process.env.GSWIKI_REQUEST_TIMEOUT_MS || 30000),
    callTimeoutMs: Number(process.env.GSWIKI_CALL_TIMEOUT_MS || 120000),
    startupTimeoutMs: Number(process.env.GSWIKI_START_TIMEOUT_MS || 15000),
    startCooldownMs: Number(process.env.GSWIKI_START_COOLDOWN_MS || 5000),
  };
}

/** The credential used for write-capable calls.
 *
 * GS Wiki treats loopback as a network location, not an identity, so a mutating call
 * needs the local owner token. An explicit GSWIKI_AUTH_TOKEN wins; otherwise the token
 * the service minted in its data root is used. A missing token is not fatal: read-only
 * calls still work, and the failure is visible on the first write.
 */
function authToken(settings = config()) {
  if (settings.token) return settings.token;
  try {
    const raw = readFileSync(join(settings.root, "owner.token"), "utf8").trim();
    return raw || "";
  } catch {
    return "";
  }
}

export async function probeHealth(timeoutMs = 1500) {
  try {
    const response = await fetch(`${config().base}/api/v1/health`, {
      signal: AbortSignal.timeout(timeoutMs),
    });
    return response.ok;
  } catch {
    return false;
  }
}

/** Bring the service up once if it is not already listening.
 *
 * DSH starts MCP servers before anything guarantees the HTTP service exists, so
 * without this a reboot leaves every memory tool failing until someone runs
 * `gswiki up` by hand. A failed attempt must not be cached: the old adapter kept
 * a rejected promise in `starting` forever, so one failed boot broke the tools
 * until DSH restarted.
 */
export async function ensureService() {
  if (await probeHealth()) return;
  const settings = config();
  if (!settings.bin) {
    throw new Error(
      `GSWiki HTTP service is not reachable at ${settings.base} and GSWIKI_BIN is unset; ` +
        "start it with `gswiki up` or set GSWIKI_BIN",
    );
  }
  if (!settings.startCooldownMs) {
    // test hook: allow every call to attempt a start
  } else if (lastFailedAt && Date.now() - lastFailedAt < settings.startCooldownMs) {
    throw new Error(
      `GSWiki failed to start ${Date.now() - lastFailedAt}ms ago; retrying in ${settings.startCooldownMs}ms`,
    );
  }
  if (!starting) {
    starting = startService().finally(() => {
      starting = null;
    });
  }
  await starting;
  if (!(await probeHealth(settings.startupTimeoutMs))) {
    throw new Error(`GSWiki did not become healthy at ${settings.base}`);
  }
}

let starting = null;
let lastFailedAt = 0;

async function startService() {
  const settings = config();
  try {
    const child = spawn(
      settings.bin,
      ["up", "--root", settings.root, "--listen", `127.0.0.1:${settings.port}`],
      {
        detached: true,
        stdio: "ignore",
        env: { ...process.env, GSWIKI_PORT: settings.port },
      },
    );
    let exitInfo = null;
    child.once("error", (error) => {
      exitInfo = `spawn error: ${error?.message ?? String(error)}`;
    });
    child.once("exit", (code, signal) => {
      exitInfo = `exited before becoming healthy (code=${code}, signal=${signal})`;
    });
    child.unref();
    const deadline = Date.now() + settings.startupTimeoutMs;
    while (Date.now() < deadline) {
      if (exitInfo) throw new Error(`gswiki start failed: ${exitInfo}`);
      if (await probeHealth(1000)) return;
      await sleep(250);
    }
    throw new Error(
      `gswiki did not become healthy within ${settings.startupTimeoutMs}ms at ${settings.base}`,
    );
  } catch (error) {
    lastFailedAt = Date.now();
    throw error;
  }
}

function timeoutFor(method) {
  const settings = config();
  return method === "tools/call" ? settings.callTimeoutMs : settings.requestTimeoutMs;
}

export async function rpc(method, params) {
  const settings = config();
  const timeoutMs = timeoutFor(method);
  const headers = { "Content-Type": "application/json", "X-GSWIKI-HARNESS": settings.harness };
  if (settings.surface) headers["X-GSWIKI-MCP-Surface"] = settings.surface;
  const token = authToken(settings);
  if (token) headers.Authorization = `Bearer ${token}`;
  await ensureService();
  let response;
  try {
    response = await fetch(`${settings.base}/api/v1/mcp`, {
      method: "POST",
      headers,
      body: JSON.stringify({ jsonrpc: "2.0", id: Date.now(), method, params }),
      signal: AbortSignal.timeout(timeoutMs),
    });
  } catch (error) {
    if (error?.name === "AbortError" || error?.name === "TimeoutError") {
      throw new Error(`gswiki ${method} timed out after ${timeoutMs}ms`);
    }
    throw new Error(`gswiki ${method} failed: ${error?.message ?? String(error)}`);
  }
  if (!response.ok) {
    throw new Error(`gswiki HTTP ${response.status} for ${method}`);
  }
  const payload = await response.json();
  if (payload.error) {
    throw new Error(payload.error.message || "gswiki error");
  }
  return payload.result;
}

function send(message) {
  try {
    process.stdout.write(`${JSON.stringify(message)}\n`);
  } catch {
    // The client closed the pipe; nothing useful remains to do.
  }
}

async function handle(raw) {
  let message;
  try {
    message = JSON.parse(raw);
  } catch {
    return;
  }
  const { id, method, params } = message;
  if (id === undefined || id === null) return; // notification

  try {
    switch (method) {
      case "initialize": {
        const initResult = {
          jsonrpc: "2.0",
          id,
          result: {
            protocolVersion: "2024-11-05",
            capabilities: { tools: {}, resources: {}, prompts: {} },
            serverInfo: { name: "gswiki", version: "0.1.0" },
          },
        };
        if (config().surface === "agent-native") {
          initResult.result.instructions =
            "Agent-native GS Wiki surface: start unfamiliar tasks with recall to get compact verified rule cards (respecting current scope); before high-impact actions use verify to check a rule is still current (single-source or stale memory is not ground truth); submit validated lessons via propose into review rather than writing canonical directly; record usage or review outcomes with feedback; inspect evidence and revision history with trace. Return to raw evidence before trusting unsupported claims.";
        }
        send(initResult);
        return;
      }
      case "tools/list":
        send({ jsonrpc: "2.0", id, result: await rpc("tools/list", {}) });
        return;
      case "tools/call":
        send({ jsonrpc: "2.0", id, result: await rpc("tools/call", params ?? {}) });
        return;
      case "resources/list":
        send({ jsonrpc: "2.0", id, result: await rpc("resources/list", {}) });
        return;
      case "resources/templates/list":
        send({ jsonrpc: "2.0", id, result: await rpc("resources/templates/list", {}) });
        return;
      case "resources/read":
        send({ jsonrpc: "2.0", id, result: await rpc("resources/read", params ?? {}) });
        return;
      case "prompts/list":
        send({ jsonrpc: "2.0", id, result: await rpc("prompts/list", {}) });
        return;
      case "prompts/get":
        send({ jsonrpc: "2.0", id, result: await rpc("prompts/get", params ?? {}) });
        return;
      case "ping":
        send({ jsonrpc: "2.0", id, result: {} });
        return;
      default:
        send({
          jsonrpc: "2.0",
          id,
          error: { code: -32601, message: `unsupported method ${method}` },
        });
    }
  } catch (error) {
    send({
      jsonrpc: "2.0",
      id,
      error: {
        code: -32603,
        message: error instanceof Error ? error.message : String(error),
      },
    });
  }
}

export function main() {
  let buffer = "";
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    buffer += chunk;
    let index = buffer.indexOf("\n");
    while (index !== -1) {
      const line = buffer.slice(0, index).trim();
      buffer = buffer.slice(index + 1);
      if (line) void handle(line);
      index = buffer.indexOf("\n");
    }
  });
  process.stdin.on("end", () => process.exit(0));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
