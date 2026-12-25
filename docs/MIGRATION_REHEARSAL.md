# GS Wiki Schema 32 → 36 离线迁移与回滚演练报告

- 演练日期：2026-12-24（Asia/Shanghai）
- 总体结论：**迁移保数据 PASS；旧二进制拒绝 v36 预期 FAIL（旧二进制实际接受并打开 v36）；快照恢复原备份的回滚路径 PASS。**
- 演练范围：全程仅操作原备份在系统临时目录下的写时复制克隆（下文用 `<rehearsal-tmp>` 指代该临时根，用 `<clone-A>`、`<clone-B>`、`<clone-C>` 指代三次独立克隆）。未向线上 18092 服务发送任何写请求或迁移请求，未停止或重启线上服务，未修改原备份、任何 auth 配置或 profile，未提交 git。
- 版本口径：新二进制为演练前刚执行的 `cargo build -q -p gswiki` 产物（`gswiki 2.0.0`，代码 `SCHEMA_VERSION = 36`，health 报告 `ranking_version = 21`）。主测旧二进制为线上 18092 正在使用的同一二进制（`gswiki 2.0.0`，线上库 `schema_version = 32`）；另测备份目录中的更旧二进制 `gswiki-old`（`gswiki 0.1.0`）。
- 隐私与凭据：本文只记录计数、哈希与状态码，不包含任何真实知识标题、正文或令牌值。临时服务的 owner token 仅由 `<clone-A>/owner.token` 读入内存用于本地回环请求鉴权，未打印或外泄，并随临时目录一起删除。

## 1. 路径与角色标签

| 相对标签 | 含义与只读/写入边界 |
| --- | --- |
| `<orig-backup>` | 只读原备份（manifest 声明 schema 32） |
| `<clone-A>` | 首次 `cp -c -R` 克隆，用于新二进制迁移与功能验证 |
| `<clone-B>` | 独立 `cp -c -R` 克隆，先迁移到 36，再交给旧二进制打开 |
| `<clone-C>` | 独立 `cp -c -R` 克隆，保持 schema 32，验证旧二进制回滚恢复 |
| `<live-18092>` | 线上运行服务，全程只做只读 `GET /api/v1/health` |

## 2. 执行步骤与耗时

1. **基线与原备份校验**：计算 `<orig-backup>/gswiki.db` 的 SHA-256，与 manifest 的 `database_sha256` 比对一致；只读获取 `<live-18092>/api/v1/health` 为 `status=ok`、`schema_version=32`。
2. **克隆 A 与迁移前快照指标**：使用 APFS 写时复制 `cp -c -R <orig-backup> <clone-A>`（含 `config.toml`、`artifacts`、`assets`，不使用指向原备份的符号链接），耗时 **25.161 s**。用 Python `sqlite3` 只读连接统计核心表计数、排序后 `knowledge_id` 集合 SHA-256 与 `PRAGMA integrity_check`。
3. **新二进制迁移 A**：运行 `gswiki serve --root <clone-A> --web <repo>/web/dist --listen 127.0.0.1:<随机端口>`，从进程启动到 `/api/v1/health` 返回 200 且 `status=ok` 共 **10.598 s**，health 报告 `schema_version=36`（服务日志显示 search index ready 后 ranking path warmed 约 9.07 s）。正常 `SIGTERM` 停服退出码 0。停服后重算计数。随后为功能验证重启一次 A，到健康耗时 **1.031 s**，仍报告 schema 36，验证后停服退出码 0。
4. **迁移后功能验证（在 `<clone-A>` 上）**：HTTP `POST /api/v1/search` 查询常见词 `"knowledge"` 返回 **HTTP 200**，`slice.items` 返回 **5 条**（未读取或输出命中文本）。HTTP `POST /api/v1/memory/capture` 写入合成标记 `migration rehearsal synthetic marker <随机后缀>` 返回 **HTTP 200**；`POST /api/v1/memory/consolidate` 返回 **HTTP 200**；随后以该合成标记做 HTTP 搜索返回 **HTTP 200**、5 条 `slice.items`（仅证明新 schema 下写入、结算与检索链路可用，不断言命中排名）。所有计数对比均在功能写入前完成，不受测试数据影响。
5. **旧二进制对 v36 的行为（`<clone-B>`）**：B 先由新二进制迁移并健康启动，停服后记录 `user_version=36` 与 DB 文件 SHA-256。随后依次运行旧二进制（线上同款 `gswiki 2.0.0`）的只读意图命令 `search --query knowledge --limit 1`（耗时 **1.238 s**）、绑定另一随机回环端口的旧二进制 `serve`（观察 **25 s** 窗口），以及 `gswiki-old 0.1.0` 的 `search`。
6. **回滚恢复演练（`<clone-C>`）**：从原备份重新克隆 C，先核验 C 的 `gswiki.db` SHA-256 与 manifest 完全一致，再直接用**旧二进制**（线上同款 schema 32 二进制）启动 `serve`（另一随机回环端口），**1.020 s** 内健康就绪，health 返回 `status=ok`、`schema_version=32`，随后正常停止（退出码 0）。C 停服后 `PRAGMA user_version` 仍为 32。
7. **收尾核验与清理**：重新计算原备份 `gswiki.db` 的 SHA-256，再次与 manifest 比对一致；只读 GET `<live-18092>/api/v1/health` 仍为 `status=ok`、`schema_version=32`。所有临时子进程均已退出（`SIGTERM` 后 `wait` 确认，退出码 0；仅对超时兜底预设了 kill，未触发），`<rehearsal-tmp>` 及所有临时克隆目录已全部删除，复查无残留目录、无残留进程。结构化证据保存在临时文件 `gswiki-rehearsal-evidence.json` 与 `gswiki-rehearsal-search-counts.json`（不含知识正文或令牌）。

## 3. 迁移前后计数对比（`<clone-A>`，功能写入前）

| 指标 | 迁移前 (schema 32) | 迁移后 (schema 36) | 结论 |
| --- | --- | --- | --- |
| `PRAGMA user_version` | 32 | 36 | 符合预期 |
| `PRAGMA integrity_check` | `ok` | `ok` | 通过 |
| `knowledge_object` 总数 | 135987 | 135987 | 一致 |
| `knowledge_object` active 数 | 134149 | 134149 | 一致 |
| 全部 distinct `knowledge_id` 排序集 SHA-256 | `6e3e98ade68f1432f3c2fc7662d5f829ce41b61ddfb3e5a44ad681ecbdeb881e` | 同左 | 完全一致 |
| active distinct `knowledge_id` 排序集 SHA-256 | `8b0f4c3db63142f50c0d2cd26e5f6a05d85011fe77a2c2861a21f2c7285aefaf` | 同左 | 完全一致 |
| `knowledge_revision` 行数 | 136028 | 136028 | 一致 |
| `relation_participant` 行数 | 199872 | 199872 | 一致 |
| `audit_operations` 行数 | 6051 | 6051 | 一致 |
| 旧事件表 `canonical_memory_event` 行数 | 3 | 3 | 一致（保留未删） |
| legacy review state（`canonical_memory_state`）行数 | 1127 | 1127 | 一致 |
| `canonical_capture` 行数 | 551 | 551 | 一致 |
| `canonical_memory_event_log` 行数 | 表不存在 | 3 | 迁移新建并回填旧事件 3 条 |
| `canonical_recall_decision` 行数 | 表不存在 | 0 | 迁移新建空表 |
| `canonical_memory_review_state_v2` 行数 | 表不存在 | 0 | 迁移新建空表（旧状态仍在 legacy 表） |

**保数据判定：PASS。** 迁移前后知识对象总数、active 数、ID 集合哈希、revision 数、关系参与者行数完全一致，未发生自动物理删除或知识丢失；新表 `canonical_memory_event_log` 回填条数（3）与旧事件表行数（3）一致。注意 v32 原库中并不存在 `canonical_memory_event_log`、`canonical_recall_decision`、`canonical_memory_review_state_v2` 三张表，它们是本次 schema 升级创建的。

## 4. SHA-256 一致性结论

- `<orig-backup>/gswiki.db` 演练前 SHA-256：`477e655af089929958dc74b0ff3ee8ad26c97e8f5823904421374997147ca22e`，与 manifest 完全一致。
- 全部演练结束、清理完成后，`<orig-backup>/gswiki.db` SHA-256 仍为上述同一值，文件字节数未变，证明**全程对原备份零写入**。期间只读统计使用 SQLite URI `mode=ro` / `immutable=1`（原库初始静态 WAL 为 0 字节）。
- `<clone-C>` 在启动旧二进制前 `gswiki.db` SHA-256 同样等于 manifest 原值，证明回滚演练的起点是未被新代码触碰的原版 schema 32 快照。
- `<clone-A>`、`<clone-B>` 迁移后 DB 文件哈希与 manifest 不同属正常（执行了迁移事务与 WAL 写入），其一致性由 `user_version=36`、`integrity_check=ok` 与上节逻辑计数/ID 哈希保证。

## 5. 旧二进制对 schema 36 的行为（预期拒绝，实际未拒绝 — FAIL）

**测试结论：FAIL（与“旧程序应明确拒绝高于支持版本的 schema”的预期不符）。** 旧程序没有拒绝 schema 36，而是静默接受并正常提供服务；但本次观察中未发生库损坏或版本回写降级。

| 测试项（对象为已升至 v36 的 `<clone-B>`） | 实际结果 | 库文件与完整性影响 |
| --- | --- | --- |
| 旧 `gswiki 2.0.0`（线上同款）`search --limit 1` | 退出码 **0**，正常输出结果（stdout 约 3905 字节），stderr 为空，耗时 1.238 s | 执行后 DB 文件 SHA-256 **改变**，`user_version` 仍为 **36** |
| 同一旧二进制 `serve` 绑定随机端口 | **未报错退出**，1.023 s 内启动健康，`/api/v1/health` 返回 `status=ok`、**`schema_version=36`** | 停服退出码 0；DB 文件 SHA-256 仍不同于旧程序运行前，`user_version=36`，`integrity_check=ok` |
| 备份旧二进制 `gswiki-old 0.1.0` `search` | 退出码 **0**，正常输出结果（stdout 约 3372 字节），stderr 为空 | 未单独改变 `user_version`（仍为 36） |

补充说明：

- 旧 `serve` 返回的 `schema_version=36` 来自对数据库 `PRAGMA user_version` 的实时读取，并不代表旧代码理解 schema 33–36 的全部语义。旧二进制运行后 `<clone-B>` 的 `knowledge_object` 总数仍为 135987，`knowledge_id` 集合哈希与迁移后完全一致，`integrity_check` 仍为 `ok`，即本次短时只读查询与空载 serve 未破坏数据。
- DB 文件字节哈希在旧二进制打开后改变，与代码行为一致：`Store::open` 每次打开都会执行 `PRAGMA journal_mode=WAL` 等 pragma 并幂等写入 `canonical_search_meta` 检索代数元数据，`search` 命令还会持久化审计/决策记录（`Store::open` 注释也说明读路径仍可能写元数据），不能将“文件 SHA 改变”直接等同于数据损坏，但它证明旧程序确实**写入了 v36 数据库文件**。
- 代码根因（`crates/engine/src/store.rs` `Store::open`）：只判断 `if version < SCHEMA_VERSION` 执行升级，对 `version > 当前二进制支持的 SCHEMA_VERSION` **没有版本上限检查或拒绝分支**。因此旧二进制只要自身最高 schema 不超过库版本，就不会跑 DDL，而是直接复用同名表继续读写。schema 32 → 36 新增的列/表若在旧代码 SQL 路径中被触碰（例如新加的 `NOT NULL` 无默认值列、事件字段语义差异），存在运行期报错或语义错写的隐患；本次短时验证未触发这类业务写入，不能据此认定长期混跑安全。

## 6. 回滚结论与操作边界

**有效回滚路径（PASS）**：停止新 schema 服务 → 保留/隔离已迁移的 v36 数据目录 → 从**未修改的原备份快照**（或迁移前验证过 SHA-256 的快照）完整恢复数据根（含 DB 与 `artifacts`/`assets`，必要时清理残留 `-wal`/`-shm`）→ 使用旧二进制启动并核验 health `schema_version=32` 与 `status=ok`。`<clone-C>` 已实测该路径可用（1.020 s 健康，schema 32，`user_version=32`）。

**禁止路径**：直接让旧二进制对已经迁移到 v36 的库做“原地回滚打开”。实测旧二进制不会拒绝，而是带着旧版 SQL 映射继续读写 v36 库；即便本次空载未出错，也缺乏 schema 语义隔离保障。回滚前若已产生 v36 新写入，恢复原备份会丢失迁移后新增写入，需先评估增量数据导出或补偿方案。

## 7. 未完成项与真实风险声明

- **未完成真实 `kill -9` / 断电故障注入**：本次停服全部走正常 `SIGTERM` 优雅停机，未模拟迁移事务执行中途进程被 `SIGKILL`、机器断电或磁盘满导致的硬中断。代码注释声称迁移 DDL、回填与 `PRAGMA user_version=36` 包在单个 `BEGIN IMMEDIATE ... COMMIT/ROLLBACK` 事务内（且 `synchronous=NORMAL`），异常时 ROLLBACK 保持版本稳定；但断电场景下 WAL 持久化、`synchronous=NORMAL` 的末批事务丢失窗口，以及 `artifacts` 文件写入与 DB 提交跨介质一致性，**未经故障注入实测，不能视为已验证**。
- **未覆盖 v36 全量写负载下的新旧并行**：只测了短时 `search`、空载 `serve` 与少量合成 capture/consolidate。旧二进制对 v36 新事件表、新 review 状态表及 recall decision 表的复杂业务写入兼容性未做穷举。
- **磁盘空间边界**：演练前系统盘可用约 39 GiB（满足 ≥35 GB 门槛）；由于使用 APFS `cp -c` 克隆，三份克隆的实际额外物理占用远低于逻辑大小（原备份逻辑体积约 4.5 GB/份，DB 约 1.43 GB）。在非 APFS 文件系统上复制三份全量数据需额外预留充足磁盘。
- **线上未执行迁移**：线上 18092 在演练前后均为 `status=ok`、`schema_version=32`。本次结论仅证明克隆副本迁移与快照回滚流程可行，且明确指出不能依赖“旧二进制自动拒绝 v36”作为防呆兜底。

## 8. 后续代码修复（新构建包含；已部署旧二进制不包含）

本工作树 `crates/engine/src/store.rs` 已补 `ensure_supported_schema_version`：当 `PRAGMA user_version > SCHEMA_VERSION` 时，`Store::open` 与 `Store::open_read_only` 都在切换 `journal_mode=WAL` 之前返回 `InvalidState` 拒绝打开。回归测试 `newer_schema_version_is_refused_before_wal_writes` 先把夹具设为 `journal_mode=DELETE` 与 `user_version=999`，确认首次实现前测试失败（旧逻辑接受并改 WAL），修复后拒绝打开、不产生 `-wal`、保持 `user_version=999` 与 `journal_mode=delete`（已 GREEN）。

边界不变：线上当前运行的 schema 32 二进制是在该修复之前编译的，**它本身仍无此上限保护**。因此回滚必须走第 6 节的“先停服、再恢复快照”，不能用线上旧进程去试开 v36 库。
