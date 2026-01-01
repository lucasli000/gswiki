# connectors/

MSP（Memory Service Protocol）连接器实例，**由脚手架生成，不是手写源**。

## 来源与刷新

每个实例是 `gswiki connector init` 的一次性生成物：

```bash
cargo run -- connector init --harness <harness> --lang python     --out connectors/<name>-python
cargo run -- connector init --harness <harness> --lang typescript --out connectors/<name>-typescript
```

- `gswiki_msp.py` / `gswiki_msp.ts` 是 `sdk/` 下单一来源的逐字节副本；
- `gswiki_connector.*` 由 `crates/cli` 内嵌模板渲染（仅替换 harness 名）；
- 实例的 `README.md` 是手写说明，不参与比对。

**不要直接编辑实例文件**：改进请落到 `sdk/` 或 CLI 模板，然后重新生成实例。CI 的 `connector drift` 步骤（`scripts/check-connectors.sh`）会对任何单边改动报错。

## 现有实例

| 目录 | harness | 语言 |
| --- | --- | --- |
| `antigravity-python/` | antigravity | Python |
| `orca-typescript/` | orca | TypeScript |
