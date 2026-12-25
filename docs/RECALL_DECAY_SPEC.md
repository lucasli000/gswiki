# 分 Scope 召回衰减契约

**状态：已实现、经独立审查与 702 项 Rust 全量测试验证，并于 2026-12-25 经 D-HIL 批准以 schema 36 不变方式热更新至线上 18092。**

本契约补齐 `docs/PRODUCT.md` 中 `active → cooling → dormant → retired` 状态轴里尚未落地的自动衰减部分。`cooling` 与 `dormant` 属于召回衰减状态，不等于复习状态，也不修改 Canonical 生命周期。

## 状态语义

| 状态 | 新查询 Search | 默认 scoped Inject | 恢复方式 |
|---|---|---|---|
| `active` | 参与 | 正常优先级 | 已在目标态 |
| `cooling` | 参与 | **降权补位**：排在同页 `active` 直接命中之后，仅在 active 不足时补入 | 同 scope 的有效 `opened`/`applied`、质量 ≥3 的 `review`，或显式恢复 |
| `dormant` | 参与（供用户找到并恢复） | **暂停默认注入**（直接命中与图扩展均在 LIMIT 前排除） | 同 scope 有效 `opened`/`applied`、质量 ≥3 的 `review`，或显式 `resume` |
| `retired` | 新链排除 | 排除 | **绝不自动恢复**；只允许显式 `restore` |

## 有效活动时间与衰减判据

衰减候选**只来自该 scope 已存在的 `canonical_memory_access_state` 行**（`recall_status IN ('active','cooling')`）。不为从未进入记忆状态的对象批量建行，不扫描全库 13 万对象。

单个对象在该 scope 的最后有效活动时间取以下时间的最大值（均按 chrono 精确 RFC3339 时间戳比较，不比字符串）：

1. `created_at`（首次进入记忆跟踪的基线）；
2. `last_opened_at` 与 `last_applied_at`（真实打开/采用）；
3. 该 scope 的 `canonical_memory_review_state_v2.last_reviewed_at`（**仅当存在质量 ≥3 的有效复习事件**才采信；以 `canonical_memory_event_log` 中 `axis='review'` 且 `quality >= 3` 的最新 `occurred_at` 为准，避免低分复习被当成正向强化）。

被动 `exposed`（仅展示）和 `quality < 3` 的复习**不重置衰减时间**。

给定注入时钟 `now` 和策略 `RecallDecayPolicy { cooling_after_days, dormant_after_days, max_batch, dry_run }`：

- 参数约束：`cooling_after_days >= 1`、`dormant_after_days > cooling_after_days`、`max_batch >= 1`，违反返回 `InvalidData`。
- 活动年龄 `< cooling_after_days`：保持现状。
- `cooling_after_days <= 年龄 < dormant_after_days`：若当前为 `active` → 目标 `cooling`；已是 `cooling` 则不因单次扫描跳级。
- 年龄 `>= dormant_after_days`：当前 `active` 或 `cooling` → 目标 `dormant`。
- 衰减本身**永不把 cooling/dormant 升回 active，永不触碰 retired**。

## 批量、事务与 epoch 规则

`apply_recall_decay(store, scope, policy, now)` 在**单个 IMMEDIATE 事务**内执行：

- 评估该 scope 全部 `recall_status IN ('active','cooling')` 行，按 `updated_at ASC, knowledge_id ASC` 稳定排序；先计算哪些行本轮真实到期需变更（`to != from`），**`max_batch` 只限制本轮实际写入的变更条数**（未到期候选不占变更配额，防止旧 `updated_at` 的近期复习对象饿死后排到期对象）。剩余到期变更自然保留到下一批次继续处理。`evaluated` 记录本轮评估的候选行总数，`changes` 为本轮实际写入变更（dry_run 下为计划变更，最多 `max_batch` 条）。
- 只有真实改变 `recall_status` 且事件写入返回 **`Inserted`** 的项才写状态并计入变更：`event_kind = Observed`、`payload = { axis: "recall", action: "decay", from, to }`，并写 `last_event_id` 与 `updated_at`（用注入的 `now`）。
- 每个真实翻转项的 `event_id` 确定性派生自 `(scope, knowledge_id, from, to, now.to_rfc3339())`。若 append 返回 **`Duplicate`**：仅当数据库当前状态已等于目标 `to` 时视为已应用（不写状态、不计变更、不推 epoch）；若当前状态仍不同于 `to`（例如同 ID 事件存在但状态被更早时间戳的反馈恢复），返回 `InvalidState` 冲突并让整个事务回滚，绝不虚报变更或推进 epoch/G。
- 一个批次若至少 1 项真实翻转（`Inserted`），**整个批次只推进一次 rank_state_epoch 和一次 G**（epoch helper 已同步 G），提交后调用一次 `note_write()`；若 0 项翻转则完全不推进。
- `dry_run = true` 返回完整计划变更的 `knowledge_id` 与目标状态，但**零写入事件/状态，零推进 epoch/G**。
- 任一项写事件或状态失败 → 整个批次 ROLLBACK，无部分状态或半个 epoch。

## 有效反馈恢复规则

在既有访问/复习投影同事务内实现（不新增第二次 epoch 推进）：

- `opened` / `applied` 真实插入（非 duplicate、非 stale）且当前 `recall_status IN ('cooling','dormant')` → 同事务改为 `'active'`。opened/applied 本来就推进一次 epoch（并同步 G），因此恢复不额外多推；`updated_at` 随本次有效反馈更新。
- `review` 有效事件且 `quality >= 3`（非 duplicate/stale）且当前 `recall_status IN ('cooling','dormant')` → 同事务改为 `'active'`（复习有效路径本就推进 epoch，不额外多推）。
- `exposed` 永不触发衰减恢复，永不改变 `recall_status`。
- `retired` 在上述任何路径下都保持 `retired`。

## HTTP 与 UI 接入

新增 `POST /api/v1/memory/decay`（走 `WriteProposal` 权限）：

- body：`{ scope: {scope_type, scope_id}, cooling_after_days?, dormant_after_days?, max_batch?, dry_run? }`。
- **`dry_run` 缺省为 `true`**（预演不写入）；只有显式传 `false` 才执行写入。返回 `RecallDecayReport`（`evaluated/cooled/dormant_marked/unchanged/dry_run/changes`）。
- 响应不删除任何知识；没有“永久删除”语义。

## 必过验收测试（先于实现跑 RED）

1. `active` 在冷却阈值前不动；到冷却阈值变 `cooling`；到 dormant 阈值直接 `active→dormant`；二次扫描已是 cooling 且未到 dormant 时 no-op 不推 epoch/G。
2. 仅 `exposed` 与低分 `review(quality<3)` 不能延缓衰减；有效 `opened`、`applied` 或 `review(quality>=3)` 更新活动时间并推迟到期。
3. 恢复对称性：`cooling` 与 `dormant` 经 `opened`/`applied`/正向 `review` 恢复为 `active` 且不额外多推 epoch；`exposed` 不恢复；`retired` 对衰减、opened/applied、正向 review 均保持 `retired`。
4. `cooling` 在 scoped Inject 中排在 `active` 之后（active 足够时不进注入，active 不足时补位），`dormant`/`retired` 不注入；Search 仍能找到 `cooling`/`dormant`。
5. `dry_run=true` 报告计划变更但零写入零 epoch/G；`max_batch` 上限生效且下批可继续；epoch 多对象只推一次；触发器故障整批回滚。
6. scope A 衰减不影响 scope B；`None` 与显式 `global` 不混用。
7. HTTP 缺省 `dry_run` 只预演，显式 `dry_run:false` 才写且幂等，权限与 `/memory/*/recall` 一致。
