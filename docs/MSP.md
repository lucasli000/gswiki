# MSP — Memory Service Protocol

GS Wiki 的唯一接入契约。任何 Agent Harness（DSH、Claude Code、Cursor、AutoGen、
LangGraph、自研框架）实现一个 thin connector 就能接入，共用同一个记忆库。

版本：`msp/1`　传输：HTTP + JSON　端点：`POST /api/v1/msp`

## 为什么是这个协议

从第一性原理推：一个外部记忆系统的价值只在四个动作上兑现——

| 动作 | 触发时机 | 各 Harness 的原生事件 |
|---|---|---|
| 取上下文 | 任务开始前 | `pre-step`、`file-open`、`agent-start` |
| 记成功 | 任务做对后 | `turn-stopping`、`assistant-stream` |
| 记失败 | 任务出错后 | `request-error`、`debug-end` |
| 记反馈 | 用户表态后 | 点赞点踩、评论 |

不同 Harness 只有**触发时机**不同，语义完全一样。协议定义七个事件，
不定义传输、不定义框架、不定义目录结构；旧客户端继续发送原有六个事件即可。

## 信封

每个请求都是一个 JSON 对象：

```json
{
  "protocol": "msp/1",
  "harness": "dsh",
  "session_id": "session-abc",
  "agent_id": "muse",
  "event": "context.request",
  "payload": { "prompt": "处理订单异常" }
}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `protocol` | 否 | 缺失按当前版本处理；版本不符返回 `EMSP_PROTOCOL` |
| `harness` | 是 | Harness 标识，非空，≤80 字符 |
| `session_id` | 否 | 会话标识，用于归属与复习调度 |
| `agent_id` | 否 | Agent 标识；缺失时回落到 `harness` |
| `event` | 是 | 见下表 |
| `payload` | 否 | 事件负载，形状见下表 |

## 事件

| 事件 | 权限 | payload | result |
|---|---|---|---|
| `context.request` | 读 | `prompt`（必填）、`max_chars`、`memory_limit`、`due_limit`、`allowlist`、`exclude`、`memory_scope` | `should_inject`、`injection`、`hits[]`、`due[]`；并增量返回 `operation_id`、`decision_id`、`rank_state_epoch`、`memory_scope`、`rendered_ids` |
| `signal.success` | 写 | `task`（必填）、`action`、`result` | `captured_id`、`memory_kind`、`queued` |
| `signal.failure` | 写 | `task`（必填）、`action`、`result`、`correction` | 同上 |
| `signal.corrected` | 写 | `task`（必填）、`action`、`result`、`correction` | 同上 |
| `signal.feedback` | 写 | `content`（必填）、`rating`、`feedback_type`（仅记意见信箱，不改变排序） | `feedback_id` |
| `memory.access` | 写 | `action`（`exposed`/`opened`/`applied`）、`operation_id`、`decision_id`、`knowledge_ids`；可选 `rank_state_epoch`（非负整数）、`memory_scope`、`event_id`、`occurred_at`（后两者 `opened`/`applied` 必填） | `inserted`、`duplicate`、`ignored_unrendered` |
| `lifecycle.end` | 写 | 空 | `flushed`、`promoted[]` |

`result` 统一带 `event` 与 `elapsed_ms`。

`memory_scope` 是可选的 `{ "scope_type": "global|harness|agent|session", "scope_id": "..." }`。缺省或 `null` 表示兼容检索（legacy unscoped），服务端不会从信封的 `harness/session_id` 自动推导 scope；`session` scope 必须与非空且相等的信封 `session_id` 一起使用。`memory.access` 只把最终写入上下文的 `rendered_ids` 记为曝光，同一 `operation_id` 重投幂等，只有同 operation 先曝光后才能提交 `opened`/`applied`。

### 权限规则

`context.request` 是读，其余是写。路由层放行读权限，handler 层再按事件判定写权限：
只有持有 `write-proposal` 以上能力的主体才能发送信号类事件。

### 凭据

匿名回环调用只能读。要写，需要本地 owner 凭据：

- 环境变量 `GSWIKI_AUTH_TOKEN`；
- 或数据根下的 `owner.token`（服务首次启动时自动生成，权限 0600）。

SDK 默认按 `GSWIKI_AUTH_TOKEN` → `<GSWIKI_ROOT>/owner.token` 顺序查找。

## 闭环语义

协议不是"写日志"。四步必须都发生，记忆才真正可用：

1. `context.request` → 拿到 `injection`，放进 prompt。
2. `signal.*` → 观察进入暂存区（`captured_id` 非空即已落盘）。
3. `lifecycle.end` → 暂存区结算，观察晋升为知识对象（`promoted` 列出 id）。
4. 之后的 `context.request` 能召回这次沉淀。

**省略第 3 步，观察就停在暂存区，永远不会被检索到。** SDK 的 `end_session()` 就是这一步。

## 错误

```json
{ "ok": false, "error": "EMSP_INVALID: unknown event \"signal.explode\"; supported events are ..." }
```

| 码 | 含义 |
|---|---|
| `EMSP_INVALID` | 信封字段不合法 |
| `EMSP_PROTOCOL` | 协议版本不匹配 |
| `EAUTH` | 缺凭据或凭据无效 |
| `EPERM` | 主体没有该事件要求的权限 |
| `ECONNECT` | 连不上服务 |

## 五行接入

### Python

```python
from gswiki_msp import GSWiki

wiki = GSWiki("my-harness")
ctx = wiki.context("处理订单异常")
print(ctx["injection"])

# 任务做完后
wiki.failure("退款", "直接退款", "用户不满", correction="应该先确认原因")
wiki.end_session()   # 结算，沉淀才会生效
```

### TypeScript

```ts
import { GSWiki } from "./gswiki_msp.ts";

const wiki = new GSWiki("my-harness");
const ctx = await wiki.context("处理订单异常");
console.log(ctx.injection);

await wiki.failure("退款", "直接退款", "用户不满", "应该先确认原因");
await wiki.endSession();
```

生成的连接器只用可擦除语法，因此 Node 22.6+、Bun、Deno 可以直接运行，不需要构建。
编译型 TypeScript 项目把 `./gswiki_msp.ts` 改成 `./gswiki_msp.js`（或开启
`rewriteRelativeImportExtensions`），这是唯一的差别。

## 一键脚手架

```bash
gswiki connector init --harness my-harness --lang python --out ./connector
gswiki connector init --harness my-harness --lang typescript --out ./connector
```

生成 SDK、连接器骨架和一份就地 README。骨架已把四个动作接到常见 agent 循环的
四个钩子上，接入是"把调用挪到正确位置"，不是再实现一遍协议。

## 注入范围与 fail closed

`context.request` 可传 `allowlist`（知识对象 id 列表）把注入限制在指定记忆内。可传 `exclude`（id 列表）排除本轮不应再注入的条目：检索对重复 query 是无状态的，调用方（如 DSH 记忆桥）应维护会话级最近注入 id 滚动集，避免同一批记忆逐轮重复占用上下文。

开发者注意：`InjectRequest` 增删线字段时，编译器会强制你更新所有构造点（生产与测试都不用 `..` 语法），随后 `inject_schema_matches_serialized_wire_fields` 测试用序列化字段集与手写 spec 双向比对，缺字段或虚构字段都会变红——字段列表无需人工记忆。剩余手工项：MSP 字段表与两个 SDK 的 `context` 方法。
DSH 记忆桥默认要求调用方提供私有的记忆白名单，公开源码不分发任何知识对象 ID。

约束按 fail closed 执行：白名单加载不到就**不注入**，而不是退回全语料。
需要放开时显式设 `inject.scope: "corpus"`。

## 协议自描述

`GET /api/v1/msp/protocol` 返回版本、端点与事件清单及其权限要求。连接器启动时读它，
确认服务端语义与自己一致，避免版本漂移后静默错配。

## Agent-native 精简工具门面

默认 MCP `Full` 门面为兼容旧宫殿库广告 49 个工具（含 43 个带 `[deprecated → ...]` 前缀的别名）。面向模型循环内的日常调用，推荐启用 `agent-native` 门面：`tools/list` 只广告 5 个动作清晰的工具，但 **`tools/call` 仍兼容全部旧工具名**（窄化只是发现层收敛，不破坏 API 兼容）。

启用方式三选一：
- stdio CLI：`gswiki mcp --surface agent-native`（或环境变量 `GSWIKI_MCP_SURFACE=agent-native`）。
- 共享 HTTP 服务：请求 `POST /api/v1/mcp` 时带请求头 `x-gswiki-mcp-surface: agent-native`——多个客户端仍共享同一个 HTTP 写者进程，不需要各自打开 SQLite 文件。非法请求头值只告警并回退服务端默认 surface。
- `plugin/gswiki-mcp-adapter`（stdio→HTTP 适配器）：在 MCP 客户端的 `env` 里设 `GSWIKI_MCP_SURFACE: "agent-native"`，适配器会自动透传为 `X-GSWIKI-MCP-Surface` 请求头，并在本地 `initialize` 中注入五工具使用指引。

五个工具与权限（无权限时不进 `tools/list`，强行调用返回 `EPERM`）：

| 工具 | 所需能力 | 用途与返回约束 |
|---|---|---|
| `recall` | `Search` | 参数 `query`（必填）、`limit`（默认 3，夹 1..8）、`max_chars`（默认 1800，夹 256..6000）、`memory_scope`、`include_evidence`。返回 `cards`（仅 active 对象）及顶层 `operation_id`/`decision_id`（供 `feedback` 回报），只对实际返回的卡片 ID 登记曝光 |
| `verify` | `Read` | `knowledge_id` 或 `query` 二选一，可选 `expected_revision` 与 `max_chars`（默认 1200）。核对当前状态与版本：`current` / `stale` / `inactive` / `not_found`，附 `current_revision`、`evidence_count`（不伪造 `verified`） |
| `propose` | `WriteProposal` | `mode` 为 `capture`（进 staging；可选 `source_ref` 来源指针与 `untrusted` 布尔标记，标不可信时自动附加 `untrusted-source` 标签并返回 `trust: untrusted_staging_only`）、`relation` 或 `summary`（进 Workshop 审核，不自动发布；作者固定为 `agent:{harness}` 保证与本地审核者身份分离） |
| `feedback` | `WriteProposal` | `mode=access`（映射 `memory_access`，幂等重投安全）或 `mode=review`（SM-2 评分 0–5，只改复习排程）或 `mode=signal`（`verdict` 为 `unhelpful`/`wrong` 时在必填的 `memory_scope` 内调用 `retire_recall` 抑制该规则后续召回，`restore` 撤销恢复；只影响传入 scope、可逆、不改 Canonical，用于「这条规则错了」的纠错闭环） |
| `trace` | `Read` | 参数 `knowledge_id` 与 `max_chars`（默认 1800）。返回真实 `state`、`head_revision`、重定向目标、最近修订、证据与相关提案状态 |

所有 5 个工具的文本返回都是合法紧凑 JSON 对象字符串，UTF-8 字符数严格 `<= max_chars`（先截短长文本字段、再移除尾部数组卡片、最后极小合法兜底），绝不按字节硬切 JSON，且不含 `now`、`elapsed_ms` 等易变噪声字段。只读 token（仅 `read` 能力无 `search` 时）只会看到 `verify`/`trace` 等匹配能力的子集；如需同时用 `recall`，token 需具备 `search` 与 `read` 能力（本地 `owner.token` 具备全部能力）。
