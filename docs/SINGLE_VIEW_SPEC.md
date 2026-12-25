# 阶段 3 单视图闭环实施规格

**状态：已锁定用于本轮实施；按 FR 逐项验收，未通过项如实标注，不拿静态按钮或后端单测冒充完整闭环。**

依据：`docs/PRODUCT.md` 与只读差距审计。保留既有未提交插件修复、ID、`msp/1`、游标、`memory_write` 立即晋升；不新增 auth、不自动物理删除、不引入 UI 框架。

## 后端契约补齐（全部可选兼容或新薄路由）

- `SearchRequest` 增 `memory_scope: Option<MemoryScope>`；在 reader compute 与 writer fallback 两处通过 `SearchService.with_memory_scope` 传递（不写入 `QuerySpec`），`None` 保持 legacy。
- `canonical_get` 响应在现有 `object/signal/identity` 旁增加 `validity`（调用现成 `validity_at`，返回三态可读结构或字符串，绝不让 unknown 冒充 expired）。
- `POST /memory/{id}/review` 增可选 `event_id/occurred_at/memory_scope`；提供 `event_id` 时走 `review_memory_with_meta`（幂等），旧请求无 `event_id` 保持 legacy 调用。`GET /memory/due` 可选显式 scope 参数走 `due_scoped`，默认 legacy。
- `POST /memory/{id}/recall` 请求 `{action: retire|restore|dormant|resume, scope, event_id, occurred_at}`，直接调 typed writer。`dormant`/`resume` 使用引擎新增 `set_recall_dormant`：同事务事件、access `recall_status`、真实翻转 rank epoch+G；缺行或重复状态为 no-op 不推进。默认 Inject（无 scope 显式要求除外）和 scoped Inject 均排除 `dormant` 与 `retired`，Search 仅排除 `retired`，因此休眠对象仍可被搜索找到并恢复。历史游标不改位置。
- 检索后用户显式确认已在页面看到结果项时，提供薄端点或复用 `/msp` 记录曝光；Web 在用户点击“已采用”前确保该结果卡已曝光，再调 `/msp` `memory.access`（`applied`）。“需要纠正”调 `signal.corrected` 并记录显式原因。“有帮助/无帮助”记录显式反馈并刷新新查询指标，绝不把普通打开详情自动记 applied。
- 审批主体收尾：`workshop_reject` 绑定 `Principal` actor；`dimensions_post` 不再信任请求体自报 actor 而改用认证 principal（保持字段兼容但忽略自报覆盖）。

## 共享布局与状态

- **方向修订（用户确认）**：固定三栏视觉已弃用，恢复以**知识宇宙铺满中央 + 可开关浮窗**为主布局；所有新功能保留在浮窗内，不回到旧互斥伪分页。
- 顶部：全局查询框（保留 `search-input`）、导入按钮、连接状态、scope 显式选择（默认 legacy-unscoped，不自动推断）。
- 桌面默认只显示完整知识宇宙；左侧 rail `结果 / 复习 / 任务 / 整理` 开关左侧工作台浮窗（内部 tab 为 `搜索 / 复习 / 待审核 / 任务 / 接入`），选中对象弹出右侧详情浮窗；桌面两个浮窗可并存，也可分别点 × 收起。浮窗与 tab 切换只切 hidden 与 `state.leftTab`，不动 `query/selectedId/reviewDrafts`。
- 小屏（≤900px）左右浮窗一次只开一个（开详情时收起左浮窗），中央保留当前对象；关闭浮窗不清查询、选中或审核草稿。`.no-webgl` 隐藏 canvas 与 scene-tools，中央立即渲染与结果浮窗同一批 `state.items` 的可读卡片，点选同样进入 `selectKnowledge`。
- 搜索/提案发布成功不得清掉 `selectedId/detail`；有选中对象时按当前版本刷新详情。

## 六个 FR 的最低闭环标准

- FR-SEARCH-01：卡片显示文字 badge（类型、证据、有效期或“未提供”、召回状态）；空结果说明 scope 和过滤器并给清除筛选、缩短查询、导入按钮；检索失败保留旧结果与 query，显示“重试”。`types.ts` 补 `grounding/usability/recall_status/direct_relevance/relevance/match_routes`。
- FR-SEARCH-02：详情显示当前修订、生命周期中文、有效期三态、召回状态、`identity.redirected`；证据状态用中文事实词（无证据/单一来源/交叉佐证/用户确认/存在冲突），禁止把 legacy 标记写成“已核验”。来源 404 显示具体原因而非静默隐藏按钮；移除双监听，点“在文档中阅读”把阅读视图放进中央可见区。
- FR-SEARCH-03：每条结果/详情可展开“为什么出现”，显示查询匹配（direct_relevance/routes）、证据（grounding/usability）、有效期、记忆类型、近期反馈、去重影响；后三项无可靠来源时显示“未提供”，不解释为低质量。
- FR-MEMORY-01：复习列表只取当前显式 scope 的 due active 项，先只显示标题，点“展开内容”后再给 0–5 分；每次尝试生成并复用固定 `event_id`，成功显示响应 `due_at` 并移出当前队列。`quality=0` 不称为退休。
- FR-MEMORY-02：详情提供有帮助/无帮助/已采用/需要纠正；带 decision 的已采用走 `memory.access` 归因，完成后提示“已记录，新查询使用新排序；当前快照顺序不变”并可用新查询验证。退休/恢复/休眠按钮独立于复习，确认文案明确非物理删除。
- FR-MEMORY-03：退休/休眠/恢复调 `/memory/{id}/recall` 带固定 event_id 和显式 scope；无物理删除按钮或“永久删除”文案。
- FR-GOV-01：待审核右栏显示两端对象内容、当前与拟议摘要 diff、validation_errors 常驻面板、split；审核意见 textarea 存 `state.reviewDrafts[proposalId]` 并作为 reject reason；发布按钮不因 `status=proposed` 忽略门控，拒绝时展示后端具体原因。
- FR-GOV-02：自动整理按钮改为“生成整理预演”，`publish:false` 为默认；逐条发布需显式点击。apply 成功右侧显示 changeset 并刷新当前选中版本，不清选中。
- FR-ONBOARD-01：空库首页提供“载入合成示例”和“导入文档”。后端 jobs 支持 `documents.import` 与 `demo.load`（文本内容先经服务端导入暂存目录/接口，或 `POST /documents/import` 接收 `{filename,text}` 落受控导入目录后 enqueue；四阶段 `parse→evidence→index→searchable` 写 job progress，幂等跳过同内容重放，合成项标 `source_kind:"synthetic"`），UI 轮询显示四阶段与失败阶段重试，完成后自动搜首条并选中。
- FR-JOB-01：左“任务”调 `GET /jobs` 展示持久任务，支持取消、失败重试（原 params）、重接管轮询；状态文案把 `succeeded` 映射“已完成”，超时分清仍在运行/已失败/状态未知。
- FR-HARNESS-01：左“接入”显示 pending captures 与暂存状态，支持 dry-run 预演结算和手动确认结算（`/memory/consolidate`），显示返回的晋升/巩固 id，点击可 `selectKnowledge`；上下文决策摘要可用 `/memory/context` 查看。

## 验证门

- 纯函数 `present.ts`（不 import `state.ts`）：编译后 `node --test` 覆盖证据/有效期/召回/任务映射、null→未提供、空结果描述、diff、超时三态。
- 零新依赖 DOM stub（`node:vm`）测试：渲染卡片 badge、无 WebGL 中央列表、tab 切换保留 query/selectedId/reviewDrafts、复习展开后才可评分、来源 404 文案。加 `web/package.json` `test` script 并接入 `scripts/ci.sh`。
- 后端测试：review 固定 event_id 重投只一次、dormant 暂停注入但 Search 可见并可恢复、retire 幂等、principal actor 覆盖自报、导入/合成 job 四阶段与幂等。
- 浏览器真实验收：用构建后的 `web/dist` 和临时库启动测试服务，浏览器访问验证三栏、搜索选择、无 WebGL `?no-webgl=1` 列表、复习/治理 tab 不丢状态（不可用浏览器则明确记录未测，并以 vm+HTTP 测试为证）。
