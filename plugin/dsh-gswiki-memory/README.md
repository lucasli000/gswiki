# dsh-gswiki-memory

Connects session lifecycle and tool execution to a local GS Wiki service (MSP `msp/1` + Pre-Action Guard HTTP).

- `agent/pre-step` requests bounded recall and optionally injects it into the turn; active injections report `memory.access` (`action: "exposed"`) with idempotent retry.
- `agent/turn-stopping` can request an explicit review before capturing observations, and flushes queued tool trajectories.
- `tools/pre-execute` calls the Pre-Action Guard (`POST /api/v1/guard/check`) after checking optional local `hardRedlines`.
- `tools/post-execute` queues redacted tool trajectories and reports them in non-blocking batches via MSP `trajectory.report`.
- The default `shadow` mode records metadata without modifying prompts.

## Guard 配置（默认安全、零误伤）

默认开启 Guard 免疫钩子，但本地硬红线默认为空数组（绝不误拦良性命令或 CI smoke），服务端不可达/超时时默认 fail-open 放行：

```json
{
  "guard": {
    "enabled": true,
    "timeoutMs": 60,
    "failOpenOnTimeout": true,
    "hardRedlines": [
      {
        "toolPattern": "bash",
        "commandIncludes": ["rm -rf / --no-preserve-root"],
        "action": "deny",
        "reason": "Local static redline: root wipe blocked"
      }
    ]
  },
  "trajectory": {
    "enabled": true,
    "batchSize": 20,
    "flushIntervalMs": 30000,
    "maxQueue": 500
  }
}
```

### 本地 `hardRedlines` 语义

- 同步执行、0 网络依赖：服务端完全宕机时本地红线仍然立即拦截。
- `toolPattern`：不含 `*`/`?` 时精确匹配工具名；含 `*`/`?` 时按通配匹配（如 `"bash*"`、`"*delete*"`）。
- `commandIncludes`：子串数组，要求全部出现在 `args.command`（或 `args.cmd`）中。
- `paramEquals`：键值对（支持点路径），要求全部等于给定值。
- 三类条件同时配置时取 **AND**；命中 `action: "deny"` 返回 `{ kind: "deny", reason }`，`"ask"` 返回 `{ kind: "ask", reason }`。
- 子代理（`origin: "subagent"`）同样经过 Guard 与本地硬红线检查，不跳过免疫。

### 服务端 Guard 与参数脱敏

- 请求发往 `${url}/api/v1/guard/check`，携带 `readOwnerToken`（`GSWIKI_OWNER_TOKEN` 环境变量或数据根 `owner.token`）Bearer 头。
- 只发送脱敏后的参数浅拷贝：剔除键名匹配 `token|secret|password|authorization|cookie|key`（大小写不敏感）的字段，字符串截断到 2000 字符；`session_id` 取 `agent.session.header.id`；`exec.param_sources` 存在时原样转发。
- 响应映射：
  - `deny` → `{ kind: "deny", reason: "<reason> 建议: <fallback_hint>" }`（无 `fallback_hint` 时不拼接建议）。
  - `ask` → `{ kind: "ask", reason: ... }`。
  - `warn` → 若 `agent.inject` 可用则注入 ≤500 字告警消息，然后 `next()` 放行。
  - `allow` → `next()`。
- 超时、网络错误或 HTTP 非 2xx：
  - `failOpenOnTimeout: true`（默认）：写一条 `guard-error` 元数据日志（不含参数值）后 `next()`。
  - `failOpenOnTimeout: false`：返回 `{ kind: "deny", reason: "Guard service unavailable" }`。
- 若要由服务端执行强制硬规则，请在 GS Wiki 数据库 `guard_rules` 表或数据根 `guard_rules.json` 中由 owner 配置可信规则，不要依赖 HTTP `extra_rules`（普通非 Admin 主体传入的 `extra_rules` 会被服务端强制按 `external_untrusted` 降级为 `warn`）。

## Trajectory 配置

- 每条记录带 `randomUUID()` 生成的幂等 `event_id`、脱敏 `safe_params`（剔除敏感键、字符串截断 512 字符）、`outcome`（`isError` 或 `kind === "block"` 记为 `failure`，否则 `success`；`external_verified` 恒为 `false`）、`duration_ms` 与 `session_id`。
- 队列长度不超过 `maxQueue`，满时丢弃最旧并累计 `dropped`；达到 `batchSize` 立即异步发送（不阻塞工具返回）。
- 剩余队列在 `settle`（`agent/turn-stopping` / `session/disposed`）和 `dispose` 时排空；周期 `flushIntervalMs` 定时器使用 `unref()`，不会阻止 Node 进程退出（`flushIntervalMs: 0` 可关闭定时器）。

## 注入范围与 fail closed

No knowledge identifiers or production allowlist are bundled. In the default allowlist
scope, injection fails closed until the operator configures a private JSON file:

```json
{
  "inject": {
    "scope": "allowlist",
    "allowlistFile": "/path/to/private/allowlist.json"
  }
}
```

An inline `inject.allowlist` array is also supported. Whole-corpus recall requires the
explicit setting `inject.scope: "corpus"`.

```bash
./install.sh
GSWIKI_BRIDGE_MODE=active ./install.sh
./uninstall.sh
npm test
# 等价于: node --test test/*.mjs
```

Logs contain operational metadata only, not prompts, knowledge text, tool parameter secrets, or credentials.
