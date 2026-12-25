# 隔离 Profile KV Cache A/B 实测报告

## v2 对照平衡实验（正式结论，替代下方样本不足的首轮 v1）

**日期：2026-12-25 · 设计修正**：v1 每组仅 2 会话，且 T1 在两组间已出现命中差异（交叉预热导致 A1 冷、B1 热），只能证明“无灾难性前缀失效”。v2 用**第 1 轮完全相同且 0 注入的基线问题**消除这一混杂因素。

- 基线筛选：第 1 个候选 T1 在 B 组 3 个会话触发了 3 次注入，按规则整批 6 会话作废，另建 6 个全新会话；最终 T1（无知识检索词锚点）经桥日志核实 **6 个会话全部 0 注入、6 条 inject-miss**。
- 正式样本：A（shadow）3 会话 + B（active，独立 `harness/kv-ab-test2` scope）3 会话，每会话 T1–T4 共 4 轮，合计 24 次真实模型调用（`kimi-coding/k3.2-flash`），全部成功，无超时。每轮按预定轮换顺序交错执行。
- T1 基线一致性：6 个会话 T1 的 prompt tokens **全部为 17,397（极差 0）**。各轮 usage 只记录数值字段。

### v2 实验区间（T2–T4，各 9 个会话轮次）

| 指标 | A（shadow） | B（active） | 差值（B−A） |
|---|---:|---:|---:|
| 累计 prompt tokens | 177,206 | 177,946 | +740 |
| 累计 cached tokens | 160,354 | 162,653 | +2,299 |
| 加权前缀命中率 | **90.49%** | **91.41%** | **+0.92pp** |
| 未命中 inputTokens | 16,852 | 15,293 | -1,559 |
| 平均 assistant output tokens/轮 | 3,295 | 2,911 | -385 |
| T2 / T3 / T4 前缀保持比（cached / 上一轮完整 prompt） | 98.6% / 100% / 100% | 99.1% / 100% / 100% | T3、T4 均为 100% |

B 组在 T2、T3 各发生 3 次真实注入（T2 共 1,728 字符，T3 共 1,047 字符），T1、T4 均为 0 注入。归属正式 6 会话的线上曝光为 6 个 operation、9 行 `exposed`（与桥 `exposure-recorded` 调用 6 次、9 个条目逐一对应），A 组曝光为 0。

### v2 结论与解释边界

- **前缀保持得到强验证**：T3、T4 两组前缀保持比均为 **100%**；T2 未命中少量 token 来自缓存块对齐边界（观测到 17,152 = 67×256 tokens）而非记忆块插入历史中部。尾部追加注入**不会破坏已有前缀**。
- **不能把省 token 归功于注入**：B 组未命中 inputTokens 少 1,559，主要受本轮 B 模型回答平均短 385 output tokens/轮影响（更短的 assistant 输出在下一轮进入历史时减少了增量）。同理 prompt 总差仅 +740 tokens。严谨结论是：注入的字符增量约等于模型回答长度的自然波动量级，且没有引发前缀重算成本。
- 每组 n=3、注入仅 T2/T3 各触发 3 次，未覆盖高频每轮注入场景；默认生产冷却 `cooldownTurns: 1` 与会话预算仍建议保持开启。

---

## v1 初步实验（仅存档，不作最终判断）

**日期：2026-12-25 · 状态：已真实执行（非估算）**

本测试在用户单独 D-HIL 批准后进行，使用独立 DSH profile `gswiki-kv-ab`（从官方 `headless` 模板生成），不修改主 `desktop` profile 的记忆桥配置。主 profile 的记忆桥在测试前后均保持 `mode: shadow`。模型路由为 `kimi-coding / k3.2-flash`，凭据通过同一 `$DSH_HOME` 的托管 credentials-local 读取，未复制或导出密钥。

## 方法

- **对照组 A（shadow）**：记忆桥 `mode: shadow`。同样请求服务端 `context.request`、同样记 bridge 日志，但不把记忆正文追加进 `messages`。
- **实验组 B（active）**：同一新版 `host.js`、`mode: active`，显式 `memoryScope = { scope_type: "harness", scope_id: "kv-ab-test" }`，`inject.scope: "corpus"`，`maxChars: 600`、`memoryLimit: 2`、`sessionMaxChars: 2400`、`cooldownTurns: 0`（关闭冷却以做最大压力测试）。
- **采样**：每组 2 个全新会话，每会话连续 4 轮用户问题（主题围绕移动 OAuth 回调、token 刷新与本地 `:5101` embedding 降级）。按轮次交错执行 `A1 → B1 → A2 → B2` 以控制时间漂移。每个 `headless` 进程退出后通过 `--session-id` 恢复原会话，因此同一组各轮在同一持久会话内连续累积。
- **计量**：挂载只读 usage 探针，监听 `assistant/message` 的 `usage` 字段（`inputTokens/cacheReadTokens/cacheWriteTokens`），不记录消息文本。加权命中率 = `sum(cacheReadTokens) / sum(inputTokens + cacheReadTokens + cacheWriteTokens)`。

## 实测结果

| 组别 | 会话样本 | 累计 prompt tokens | 累计 cached tokens | 未命中 tokens | 总加权命中率 | 第 2–4 轮加权命中率 |
|---|---:|---:|---:|---:|---:|---:|
| A（shadow） | 2 | 178,633 | 145,234 | 33,399 | 81.30% | 85.45% |
| B（active） | 2 | 185,851 | 160,392 | 25,459 | 86.30% | 83.37% |

逐会话总加权命中率：A1 = 74.49%（首轮冷启动命中偏低）、A2 = 87.98%；B1 = 85.40%、B2 = 87.24%。首轮会命中刚跑完的邻近会话共享前缀，存在调度运气噪声，因此主要参考第 2–4 轮稳态值。

B 组两次 `bridge` 日志合计记录 8 次 active 注入、3,598 字符（约每会话 1,799 字符，未触及 2,400 字符会话上限）。

## 关键结论

1. **未观察到前缀失效崩塌**：第 2–4 轮中，四个会话每个请求的 `cacheReadTokens` 都接近或精确等于**上一轮的完整 prompt tokens**（例如 B1 第 3 轮 prompt 24,996，cached 恰好 20,654，等于第 2 轮完整 prompt）。这证明桥接层尾部追加且正文确定性（30 次连续请求正文哈希 1 种）保住了旧前缀，记忆块没有插进历史中间。
2. **真实代价是持久历史累积**：B 组平均每会话累计 prompt 为 92,925 tokens，A 组为 89,316 tokens，增量约 **+3,609 tokens/会话（约 +4.0%）**，来自持久化后跨轮重发的注入块。第 2–4 轮稳态加权命中率变化为 **85.45% → 83.37%（-2.08 个百分点）**。
3. **预算与隔离生效**：`sessionMaxChars` 限制了单会话累计注入字符；A/B 在线上库产生的 12 条 `exposed` 事件全部落在专用 `harness/kv-ab-test` scope，对照组为 0，其他 scope 零污染。
4. **不夸大样本结论**：每组仅 2 个会话，命中率差异包含模型回答长度波动。可以确认的是“尾部注入不破坏前缀缓存”，不能据此声称 active 注入比 shadow 更省 token；长会话切生产 active 前应开启会话预算并分批观察。

## 保留产物与边界

- 汇总数据保存在测试机临时目录 `/tmp/gswiki-kv-ab/ab-summary.json`（临时文件，重启可能清理）。
- 线上 18092 已升级至 schema 36；回滚使用升级前创建的在线一致性快照与旧二进制副本（见 `docs/MIGRATION_REHEARSAL.md` 回滚原则）。真实断电/`SIGKILL` 场景未做故障注入。
