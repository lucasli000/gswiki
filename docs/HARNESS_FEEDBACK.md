# Harness 决策与反馈契约

**状态：C4 已闭合并完成真链路验收（2026-12-25 复测：跨进程 `harness_e2e` 1/1、桥测试 36/36 全绿，全工作区 Rust 测试与 Clippy 通过）。通用引擎入口另增 `msp::handle_with_embedder`，旧 `handle` 保留为无向量兼容包装。**

验收依据：`crates/cli/tests/harness_e2e.rs` 使用真实 `gswiki serve` + TS/Python SDK + 真实 `host.js` active/shadow + MCP stdio 验证曝光幂等与未渲染项零曝光；`plugin/dsh-gswiki-memory/test/bridge.test.mjs` 覆盖预算、冷却、指纹、曝光重试与失败隔离。

本契约保持 `msp/1`、旧响应字段、旧游标与 `memory_write` 立即晋升兼容。MemoryScope 是归因与状态隔离键，不是授权证明；本阶段不新增 auth。

## 请求与响应

请求使用可选 `payload.memory_scope`。缺省或 `null` 保持 legacy-unscoped，不得从 harness、agent、session 自动推导 scope，也不得复用 `inject.scope=allowlist|corpus`。原生 Inject 增加可选 `session_id`；session scope 必须与其精确匹配，缺失或不匹配明确拒绝。

Inject、Memory Context、MSP EventResult 与 SDK 响应增加可选 `operation_id`，并透传 `decision_id/rank_state_epoch/memory_scope/rendered_ids`。实际 Search 后 operation 来自本次 `SearchOutcome`；重复请求可复用 decision，但必须有新 operation/run/audit。未发生 Search 时身份字段为空，`rendered_ids=[]`。

Context 必须由自己的最终 formatter 收集实际完整写入的 direct IDs，不能照抄 primary Inject 的列表。引擎增加 `_with_embedder` 包装，旧函数保留并以 None 调用；HTTP 的 MSP reader、rebuild fallback、Context、Inject 使用同一 registry embedder。

## 最终渲染证据

服务端在 operation/audit 旁持久化最终 Inject/Context render manifest，至少包含对象、原修订、operation、decision、scope 与实际渲染位置。按引用记录曝光时，服务端根据 operation/decision/epoch/scope 加载这份证据，不按 decision 查“最新 run”，不使用当前 head 代替原修订，不伪造 SearchOutcome。

保留现有 `record_exposed(SearchOutcome)` 兼容入口，新增按引用记录入口。图扩展、预算截断和 Context 二次格式化必须以最终 manifest 为准；hits 尾部、due、session 附带项不算曝光。

## 反馈入口与幂等

`msp/1` 增加写事件 `memory.access`，action 为 `exposed/opened/applied`，负载携带真实 operation/decision/epoch/scope/knowledge IDs；opened/applied 另带 event_id 与实际 occurred_at。MCP 与 SDK 提供对应薄封装，沿用现有 WriteProposal 与权限矩阵。

曝光键继续使用 `operation_id + scope + knowledge_id`：

- 同一 operation 重投返回 duplicate，事件数、exposed_count、epoch、G 不增加。
- 相同查询的新请求产生新 operation；再次真实追加可记新曝光。
- 一个 operation 在同一 scope/object 上只代表一次交付；再次交付前重新请求 context。
- DSH 只在 active 文本已加入返回 messages 后记录 exposed；shadow、miss、超预算、空 rendered IDs 均不记。
- 反馈失败记录 `exposure-error`，不撤回已构造的提示追加，不谎报已保存。
- 不把普通读取自动记 opened，不把任务成功、lifecycle.end 或工具调用数自动记 applied。

## 真链路完成门

- 真实 loopback HTTP 上，TS/Python SDK 分别跑旧请求与 None/global/harness/agent/session 矩阵；旧 `msp/1` 字段不变，session 不匹配拒绝，无自动回退。
- embedder spy 覆盖 MSP reader、rebuild、Context、Inject 与真实 MCP stdio；重复请求 decision 相同、operation/run/audit 不同。
- 真实 host.js 钩子连接真实 HTTP：active 追加后才出现 exposed；三个 hits、两个 rendered 时第三项零曝光；shadow/miss/超预算零事件。
- 同 operation 曝光重投只一行、计数一、epoch/G 不变；重新请求并再次追加产生新 operation、第二行、计数二。
- 真实 MCP stdio 显式提交 opened/applied；未 exposed、错 decision/scope/修订均拒绝，同 event_id 重投不推进 epoch。
- DSH 钩子+MSP 与另一 Harness 的 SDK+MSP 共享同一服务库，验证写入、结算、下一轮召回和 scope 隔离。
- 旧 JSON `memory_write` 仍当次返回 knowledge_id/promoted；旧匿名读与 owner 写权限不变。

engine-only 测试和 mock fetch 不能代替上述真链路验收。

## 锁定的实现接口（C4 各组共用）

- schema 36 新增两张表：`canonical_memory_render_operation(operation_id PK, decision_id, rank_state_epoch, scope_type, scope_id, created_at)` 与 `canonical_memory_render_item(operation_id, knowledge_id, revision_id, PRIMARY KEY(operation_id,knowledge_id))`。不保存未渲染候选。
- `InjectRequest` 增加 `session_id: Option<String>`；`InjectResult`、`MemoryContextResponse`、MSP `EventResult` 增加可选 `operation_id`，Context 与 MSP 同时返回 `rendered_ids`。
- `inject_with_embedder` 在 Search audit 持久化后写 render operation/items；`build_context_with_embedder` 同样处理。MSP `handle_context_compute_with_embedder` 返回 `(EventResult, Option<SearchAudit>)`，EventResult 内部携带 `render_items`（`#[serde(skip)]`），HTTP 在 `persist_audit` 后调用 `persist_event_render_manifest(store, &result)`；MSP `handle` 一体路径也负责持久化。同一 `operation_id` 重复持久化仅在 header 与全部 items 完全一致时幂等成功，否则报错且不覆盖原 manifest。
- 新模块 `crate::render_feedback` 提供：
  - `RenderFeedbackAction { Exposed, Opened, Applied }`
  - `RenderFeedbackRequest { action, operation_id, decision_id: Option<String>, rank_state_epoch: Option<u64>, memory_scope: Option<MemoryScope>, knowledge_ids: Vec<String>, event_id: Option<String>, occurred_at: Option<String> }`（`memory_scope=None` 表示 legacy-unscoped；scope 字段须与 manifest 精确一致）
  - `RenderFeedbackOutcome { inserted: u64, duplicate: u64, ignored_unrendered: u64 }`
  - `record_render_feedback(store: &Store, request: &RenderFeedbackRequest) -> Result<RenderFeedbackOutcome>`。引用路径的 Opened/Applied 必须同时提供非空 `event_id` 与合法非空 `occurred_at`，且要求存在**同一 `operation_id`** 下、同 scope/对象/原修订的曝光记录（legacy 直接 `record_opened` 接口保持原规则）。`rank_state_epoch` 若传值则必须是合法非负整数，字符串、负数或浮点明确报错。
- `memory.access` 是 `EventKind::MemoryAccess`（字符串 `"memory.access"`，`requires_write=true`，加入 `ALL_EVENTS` 后数组长度为 7）。payload 字段为 `action`、`operation_id`、`decision_id`、`rank_state_epoch`、`memory_scope`、`knowledge_ids`、`event_id`、`occurred_at`。返回 `EventResult` 新增 `inserted`、`duplicate`、`ignored_unrendered`。
- Exposed 事件 payload 对引用路径写 `evidence="render_manifest_v1"` 与真实 `operation_id`，event_id 仍为现有 `exposed_event_id`；内部校验改查 render item。引用路径 Opened/Applied 要求**同一 `operation_id`** 下已有同 scope/object/revision 的 `render_manifest_v1` 曝光（不同于旧 `record_opened`/`record_applied` 的同 decision 规则），`occurred_at` 必填合法 RFC3339；event_id 按请求 `event_id` 与对象生成确定性值，同一请求重投不增计数或 epoch/G。
- MCP 写工具名 `memory_access`，参数与 `memory.access` payload 相同，经 `record_render_feedback` 返回结果；`canonical_search` 可选 `memory_scope`，`memory_retrieve` 可选 `memory_scope` 并在旧 `results` 旁增量返回 `operation_id/decision_id/rank_state_epoch/memory_scope`。
- SDK：TS `context(..., options)` 增 `memoryScope?: MemoryScope | null`，新增 `exposed(input)`、`opened(input)`、`applied(input)` 调 `memory.access`；Python `context(..., memory_scope=None)` 与同名三方法。scope 类型均为 `{scope_type, scope_id}`。
