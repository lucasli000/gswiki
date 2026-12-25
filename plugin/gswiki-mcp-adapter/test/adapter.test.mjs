import assert from "node:assert/strict";
import { createServer } from "node:http";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

import { ensureService, rpc } from "../index.js";

const tempDir = mkdtempSync(path.join(tmpdir(), "gswiki-adapter-test-"));

// Each test owns its environment: a leaked GSWIKI_* variable is how a timeout test
// silently becomes a "binary missing" test.
test.beforeEach(() => {
  for (const key of Object.keys(process.env)) {
    if (key.startsWith("GSWIKI_")) delete process.env[key];
  }
});

function listen(handler) {
  return new Promise((resolve) => {
    const server = createServer(handler);
    server.listen(0, "127.0.0.1", () => {
      resolve({ server, port: server.address().port });
    });
  });
}

function setBase(port) {
  process.env.GSWIKI_URL = `http://127.0.0.1:${port}`;
}

test.after(() => rmSync(tempDir, { recursive: true, force: true }));

test("rpc forwards the JSON-RPC payload and returns the result", async () => {
  const { server, port } = await listen((request, response) => {
    if (request.url.endsWith("/health")) {
      response.writeHead(200, { "content-type": "application/json" });
      response.end(JSON.stringify({ status: "ok" }));
      return;
    }
    let body = "";
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      const parsed = JSON.parse(body);
      response.writeHead(200, { "content-type": "application/json" });
      response.end(JSON.stringify({ jsonrpc: "2.0", result: { echoed: parsed.method } }));
    });
  });
  setBase(port);
  process.env.GSWIKI_BIN = "";
  try {
    const result = await rpc("tools/list", {});
    assert.deepEqual(result, { echoed: "tools/list" });
  } finally {
    server.closeAllConnections?.();
    server.close();
  }
});

test("a hanging request times out with an explicit error", async () => {
  const { server, port } = await listen((request, response) => {
    if (request.url.endsWith("/health")) {
      response.writeHead(200, { "content-type": "application/json" });
      response.end(JSON.stringify({ status: "ok" }));
      return;
    }
    // never respond to the MCP call
  });
  setBase(port);
  process.env.GSWIKI_REQUEST_TIMEOUT_MS = "120";
  try {
    await assert.rejects(rpc("tools/list", {}), /timed out after 120ms/);
  } finally {
    delete process.env.GSWIKI_REQUEST_TIMEOUT_MS;
    server.closeAllConnections();
    server.close();
  }
});

test("ensureService reports a missing binary instead of hanging", async () => {
  const { server, port } = await listen((request, response) => {
    response.writeHead(503);
    response.end();
  });
  setBase(port);
  process.env.GSWIKI_BIN = "";
  try {
    await assert.rejects(ensureService(), /GSWIKI_BIN is unset/);
  } finally {
    server.closeAllConnections();
    server.close();
  }
});

test("a failed start is retried on the next call, not cached forever", async () => {
  const { server, port } = await listen((request, response) => {
    response.writeHead(503);
    response.end();
  });
  setBase(port);
  const marker = path.join(tempDir, "attempts.log");
  const failingBin = path.join(tempDir, "failing-gswiki.sh");
  writeFileSync(failingBin, `#!/bin/sh\necho attempt >> "${marker}"\nexit 1\n`);
  chmodSync(failingBin, 0o755);
  process.env.GSWIKI_BIN = failingBin;
  process.env.GSWIKI_START_TIMEOUT_MS = "8000";
  process.env.GSWIKI_START_COOLDOWN_MS = "0";
  try {
    await assert.rejects(ensureService(), /start failed|did not become healthy/);
    await assert.rejects(ensureService(), /start failed|did not become healthy/);
    assert.equal(readFileSync(marker, "utf8").trim().split("\n").length, 2, "each call retries");
  } finally {
    delete process.env.GSWIKI_BIN;
    delete process.env.GSWIKI_START_TIMEOUT_MS;
    delete process.env.GSWIKI_START_COOLDOWN_MS;
    server.closeAllConnections();
    server.close();
  }
});

test("a healthy service is reused without spawning", async () => {
  const { server, port } = await listen((request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({ status: "ok" }));
  });
  setBase(port);
  const marker = path.join(tempDir, "reuse-attempts.log");
  const failingBin = path.join(tempDir, "reuse-gswiki.sh");
  writeFileSync(failingBin, `#!/bin/sh\necho attempt >> "${marker}"\nexit 1\n`);
  chmodSync(failingBin, 0o755);
  process.env.GSWIKI_BIN = failingBin;
  try {
    await ensureService();
    assert.equal(existsSync(marker), false, "a healthy service must not be started twice");
  } finally {
    delete process.env.GSWIKI_BIN;
    server.closeAllConnections();
    server.close();
  }
});

test("stdio proxy forwards resources/read and prompts/get instead of rejecting them", async () => {
  // 回归：适配器曾代理 list 却不代理 read/get——客户端能列出资源却永远读不到。
  const seen = [];
  const { server, port } = await listen((req, res) => {
    // GET /api/v1/health 是 ensureService 的探针；POST /api/v1/mcp 才走 JSON-RPC。
    if (req.method === "GET") {
      res.setHeader("content-type", "application/json");
      res.end("{}");
      return;
    }
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => {
      const parsed = JSON.parse(body);
      seen.push(parsed.method);
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({ jsonrpc: "2.0", id: parsed.id, result: { echoed: parsed.method } }));
    });
  });
  try {
    const { spawn } = await import("node:child_process");
    const child = spawn(process.execPath, [path.join(import.meta.dirname, "..", "index.js")], {
      env: { ...process.env, GSWIKI_URL: `http://127.0.0.1:${port}` },
      stdio: ["pipe", "pipe", "ignore"],
    });
    const replies = new Map();
    let buffer = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buffer += chunk;
      let index = buffer.indexOf("\n");
      while (index !== -1) {
        const line = buffer.slice(0, index);
        buffer = buffer.slice(index + 1);
        if (line.trim()) {
          const message = JSON.parse(line);
          replies.set(message.id, message);
        }
        index = buffer.indexOf("\n");
      }
    });
    const request = (id, method, params) =>
      new Promise((resolve, reject) => {
        const deadline = setTimeout(() => reject(new Error(`no reply for ${method}`)), 5000);
        const poll = setInterval(() => {
          if (replies.has(id)) {
            clearInterval(poll);
            clearTimeout(deadline);
            resolve(replies.get(id));
          }
        }, 10);
        child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
      });
    try {
      const read = await request(1, "resources/read", { uri: "/k/kno_1.md" });
      assert.equal(read.result?.echoed, "resources/read");
      const prompt = await request(2, "prompts/get", { name: "recall" });
      assert.equal(prompt.result?.echoed, "prompts/get");
      assert.deepEqual(seen, ["resources/read", "prompts/get"]);
    } finally {
      child.kill();
    }
  } finally {
    server.closeAllConnections?.();
    server.close();
  }
});

test("rpc sends X-GSWIKI-MCP-Surface header only when GSWIKI_MCP_SURFACE is set", async () => {
  const seenHeaders = [];
  const { server, port } = await listen((request, response) => {
    if (request.url.endsWith("/health")) {
      response.writeHead(200, { "content-type": "application/json" });
      response.end(JSON.stringify({ status: "ok" }));
      return;
    }
    seenHeaders.push(request.headers["x-gswiki-mcp-surface"] ?? null);
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({ jsonrpc: "2.0", result: { ok: true } }));
  });
  setBase(port);
  try {
    await rpc("tools/list", {});
    process.env.GSWIKI_MCP_SURFACE = "agent-native";
    await rpc("tools/list", {});
    assert.deepEqual(seenHeaders, [null, "agent-native"]);
  } finally {
    server.closeAllConnections?.();
    server.close();
  }
});

test("stdio initialize advertises routing instructions only for agent-native surface", async () => {
  const { server, port } = await listen((request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({ status: "ok" }));
  });
  const { spawn } = await import("node:child_process");
  async function initOnce(surfaceEnv) {
    const env = { ...process.env, GSWIKI_URL: `http://127.0.0.1:${port}` };
    if (surfaceEnv) env.GSWIKI_MCP_SURFACE = surfaceEnv;
    const child = spawn(process.execPath, [path.join(import.meta.dirname, "..", "index.js")], {
      env, stdio: ["pipe", "pipe", "ignore"],
    });
    try {
      return await new Promise((resolve, reject) => {
        let buf = "";
        const timer = setTimeout(() => reject(new Error("initialize timeout")), 4000);
        child.stdout.setEncoding("utf8");
        child.stdout.on("data", (chunk) => {
          buf += chunk;
          const line = buf.split("\n")[0];
          if (line.includes('"id":1')) {
            clearTimeout(timer);
            resolve(JSON.parse(line));
          }
        });
        child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }) + "\n");
      });
    } finally {
      child.kill();
    }
  }
  try {
    const nativeInit = await initOnce("agent-native");
    assert.equal(typeof nativeInit.result.instructions, "string");
    for (const tool of ["recall", "verify", "propose", "feedback", "trace"]) {
      assert.ok(nativeInit.result.instructions.includes(tool), `missing ${tool}`);
    }
    const defaultInit = await initOnce("");
    assert.equal(defaultInit.result.instructions, undefined);
  } finally {
    server.closeAllConnections?.();
    server.close();
  }
});
