# dsh-gswiki 插件包

GS Wiki（高斯泼溅知识宇宙）的 DSH 插件封装。Host 半侧启动或复用本地 Rust 服务、注册 Agent 工具和 `/gswiki/` 代理，Client 半侧在 DSH 左侧导航追加「知识宇宙」入口。

## 包内结构

```
dsh-gswiki/
├── package.json      # DSH 插件声明（dsh.client + dsh.bundle.patch）
├── host.js           # 服务生命周期 + Agent 工具 + /gswiki 代理
├── client.js         # 左侧导航入口
├── bin/gswiki        # Rust CLI 可执行文件（macOS arm64）
├── web/              # 打包后的前端资源
├── cordis.patch.yml  # DSH 装载声明（id: gswiki）
├── install.sh        # 安装：复制包、注册 loader 条目、同步 pnpm、签名
├── uninstall.sh      # 卸载：移除条目、备份目录、保留数据
└── test/host-smoke.mjs
```

## 安装

```bash
# 1. 先构建（仓库根目录）
./scripts/build-plugin.sh

# 2. 安装到当前 DSH profile（默认 desktop）
cd plugin/dsh-gswiki && ./install.sh

# 也可以用自定义 profile：
# DSH_PROFILE=desktop ./install.sh
```

安装脚本会：

- 在 `~/.dsh/profiles/<profile>/plugins/dsh-gswiki` 创建副本，旧版本备份为 `dsh-gswiki.backup.<timestamp>`；
- 写入 `cordis.patch.d/dsh-gswiki.yml` 并在 `cordis.patch.yml` 追加托管块（幂等），否则 DSH 不会加载插件；
- 同步 pnpm workspace，并在 macOS 上重新 ad-hoc 签名二进制。

**知识数据不在包内**：固定使用 `~/.gswiki/data`，重装插件不丢数据。装完重启 DSH 生效。

## 卸载 / 回滚

```bash
./uninstall.sh              # 移除 loader 条目和插件目录，保留知识数据
./uninstall.sh --purge-data # 额外提示你手动清理 ~/.gswiki/data
```

回滚旧版本：卸载后把 `plugins/dsh-gswiki.backup.<timestamp>` 改回 `plugins/dsh-gswiki`，再跑一次 `install.sh` 让 loader 条目指回标准包名。卸载后重启 DSH 生效。

## Agent 自主整理

根 Agent 自动获得 `gswiki` 工具，可执行 `mine / propose / review / apply / reject / search / summary_draft`。模型先取证，再提交关系、摘要或清洗候选；证据质量门通过后才允许确认应用。merge/prune 仍需用户额外确认。

摘要分三层：Canonical 当前修订、只读抽取草稿、LLM 摘要候选。候选发布后生成新修订，不覆盖历史文本。

## 数据与多 Harness 接入

- 数据目录：`~/.gswiki/data`（harness 无关，`GSWIKI_HOME` 可覆盖）。
- 多个 Harness 共享同一个本地服务，通过 HTTP `/api/v1/*` 或 MCP `/api/v1/mcp` 访问；不要各自直接打开 SQLite 做写操作。
- 迁移旧记忆宫殿请使用 CLI `gswiki import-legacy`，不要直接修改 `~/.dsh/memory/memory.db`。

其他 harness 的接入方式见 [MSP 接入协议](../../docs/MSP.md) 与 [跨 Harness 反馈与曝光约定](../../docs/HARNESS_FEEDBACK.md)，或用 [scripts/harness-mcp.sh](../../scripts/harness-mcp.sh) 生成配置。

## 端口与冲突

默认监听 `127.0.0.1:18092`。可通过 `GSWIKI_PORT` 修改端口，通过 `GSWIKI_DATA_DIR` / `GSWIKI_HOME` 修改数据目录；重启 DSH 后生效。端口已有健康服务时插件直接复用，不会报错或抢占。

## 与独立服务的关系

插件不拥有数据，也不独占端口。启动时先探测 `http://127.0.0.1:18092/api/v1/health`：

- 已运行 → 直接复用（例如由 `gswiki up` 或另一个 harness 启动的实例）。
- 未运行 → 拉起一个子进程，并在插件卸载时只停止自己启动的那个。

```bash
# 独立托管服务（不依赖 DSH）
gswiki up     --root ~/.gswiki/data --web <plugin>/web
gswiki status --root ~/.gswiki/data
gswiki down   --root ~/.gswiki/data
```

## 验证

```bash
node test/host-smoke.mjs
```

该测试使用临时数据目录和独立端口，验证服务启动、Web 路由、Agent 工具、挖掘与复核，不读取 live DSH 配置。
