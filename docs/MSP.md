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
