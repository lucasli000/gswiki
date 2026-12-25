# 召回缓存一致性契约

**状态：C0–C4 已完成，Inject/Context 切片与向量跨连接反例均已验收通过（2026-12-25 实测全绿）。**

验收依据：`memory_inject` 16/16、`retrieval_generation` 4/4、`vector_atomicity` 17/17、`retrieval_outbox_atomicity` 14/14、`retrieval_writers` 56 通过（1 忽略）均 0 失败；全工作区 `cargo test` 0 失败、严格 Clippy `-D warnings` 通过。进程级真实 `SIGKILL` 事务/DDL 回滚由 `crash_recovery`（5 项，含先提交后杀阳性对照）验证；仅**整机物理断电/硬件掉电**未做故障注入，不作已验证声称。

本契约解决外层注入缓存、持久 Search chain 与投影写版本不一致的问题。完成标准是全文验收矩阵通过，不以某个局部测试或单个子阶段 GREEN 代替。

## 核心决策

外层 `InjectResult` 进程缓存退出正确性路径。每次注入都实时执行 allowlist、exclude、direct gate、图扩展、due、memory kind、context 装饰和预算格式化；Search chain 只缓存候选与稳定排序，不再缓存整个注入结果。

每库设置单调 `retrieval_generation`（简称 `G`）。所有改变召回正文、排序、图、完整性或记忆标签的写入，必须用统一 `&Connection` helper 在同一 SQLite 事务推进 `G`；进程内 `note_write` 只负责本地优化，不能承担跨进程正确性。

fresh Search 使用 v4 链键 `H(request_hash, normalized_scope, G)`。request hash 不变，旧 v2/v3 decision 的派生算法不变；旧 cursor 按持久 decision 读取原链，不与当前 `G` 比较。只有新查询读取当前 `G`。`SnapshotSelector::At` 先按指定 snapshot 与原 request hash 选择最近保留的 v2/v3/v4 链，找不到才返回历史无保留结果错误。

逻辑 decision 去重，每次请求都有新 operation/run/audit。chain 命中不等于跳过 run；任何缓存都不得返回尚未持久化 decision 的结果。

## 写入与失效矩阵

| 写入源 | 影响 | 必须验收 | 版本要求 |
|---|---|---|---|
| publish/revise/merge/prune/split | 文本、对象、关系 | 正负链跨进程更新 | Canonical `G` |
| outbox 重放与 rebuild | document、FTS、索引 | 失败不缓存健康负链 | 同批 `G+I` |
| vector units/backfill/refresh/clear | 语义候选与模型代际 | 同 embedder、同数量也失效 | 同批 `G+V` |
| legacy record_access | 首次 due、legacy recency | 无 due 变有 due | access 事务 `G` |
| canonical_access_stat | Activation 排序 | 近分项跨进程换序 | usage 事务 `G` |
| opened/applied/review | rank epoch、due、importance | 重放/no-op 不推进 | 同时推进 `G` |
| exposed | 只记曝光，不改排序 | 重放不推进 | 当前可 `0` |
| review/recall retire/restore | scoped due/visibility | scope 隔离，恢复可逆 | 同事务 `G` |
| memory_kind | 正文标签、session event | 跨进程改标签与事件 | kind 事务 `G` |
| integrity rebuild | rank、usability、trust | 不混用新旧投影 | rebuild 事务 `G` |
| signal/domain/relation_dim | authority、domain、spread | 跨进程重投影生效 | 各事务 `G` |
| decision/run/audit/chain 行 | 审计与缓存自身 | 不形成读写反馈循环 | 不推进 `G` |

直接 SQL、备份覆盖不在内置写入契约内；支持这些操作时必须同时推进 `G`，或作为新库启动。

## 读取与时间语义

fresh compute 在同一 SQLite read snapshot 读取 `G`、canonical/index commit 与活动向量代际。compute 期间的写入只影响下一 `G`；文档进程缓存至少以 store+`G` 为键。outbox/index 的应用事件、processed、watermark、index_commit、`G` 必须原子提交。

`due_at <= now` 与 session 滚动窗口每次实时计算，等号时刻包含。Activation 的请求级 `ranked_at` 进入 v4 fresh chain key，不设置隐藏时间桶；旧 cursor 固定原排序。Rrf/Fusion 不因为 wall clock 强制失效。

embedder 查询失败、超时或降级不得持久化成健康负 chain。失败恢复后必须重新计算。

## 向量发布协议

同 embedder 的 units、backfill、refresh、清理和 stale 转换与 `G` 同事务提交。向量读取必须匹配活动代际、model/dim、current head revision 与 current unit content hash。

异 embedder 在连接内 TEMP staging 构建完整新代际，构建期不得混入活动表。完成后在一个事务执行双向等集校验、活动代际与 metadata 切换、`G` 推进和提交；崩溃或中断继续使用旧活动代际。公开低层写入不得绕过活动模型约束或用不完整覆盖标记 ready。

## 实施阶段与完成门

| 阶段 | 内容 | 完成门 |
|---|---|---|
| C0 | 锁定契约、fixtures、全部 RED | 每项失败原因正确 |
| C1 | 移除 Inject 外层缓存；`G` 与 v4 fresh chain | 双进程正负链、旧游标通过 |
| C2 | Canonical/outbox/memory/projection writer 全覆盖 | writer×generation 矩阵通过 |
| C3 | 向量代际、失败恢复、原子发布 | 向量与故障矩阵通过 |
| C4 | MSP/MCP/SDK 传播、全量与性能回归 | 真链路与全量检查通过 |

任何阶段发现新写入源，先补入矩阵和 RED，再实现。不得把 C1–C3 单独称为“缓存一致性完成”。

## 必过反例

- Canonical 正负链跨进程新增、改文、merge/prune/split，同 commit reproject。
- outbox retry/dead、索引标记与 generation 故障回滚。
- 同 embedder backfill 负变正、同数量重嵌正变新、异 embedder 原子切换、stale revision 不匹配。
- legacy access 首次 due、access_stat Activation 换序、review/recall 退休恢复。
- memory kind、integrity、signal/domain/relation_dim 跨进程重投影。
- due 等号与下一时刻、session cutoff、Activation 新 ranked_at；测试注入时钟，不 sleep。
- 每请求 run、decision 去重、audit 失败不发布无 backing decision。
- 迁移前持久 v2/v3 fixture 的 decision、hash、分页在 generation 推进后不变。
- scope None/global/named 不共享、不回退；allowlist/exclude/budget 在 chain 命中后仍实时生效。

最终必须通过 `cargo test --workspace --quiet`、严格 Clippy、rustfmt、差异检查与独立质量审查。MSP 真链路不得由 engine-only 测试代替。
