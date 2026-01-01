#!/usr/bin/env bash
# 为一个随机 harness 配置 GS Wiki HTTP MCP 接入（打印配置，不自动改写 harness 配置）。
set -euo pipefail

VERSION="0.1.0"
HARNESS="${1:-generic}"
URL="${GSWIKI_MCP_URL:-http://127.0.0.1:18092/api/v1/mcp}"
BIN="${GSWIKI_BIN:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/target/release/gswiki}"
DATA="${GSWIKI_DATA_DIR:-${HOME}/.gswiki/data}"

case "${HARNESS}" in
  claude)
    cat <<EOF
# Claude Code：把 GS Wiki 注册为 HTTP MCP 服务
claude mcp add --transport http gswiki ${URL}

# 若 harness 只支持 stdio：
claude mcp add gswiki -- ${BIN} mcp --root ${DATA}
EOF
    ;;
  json)
    cat <<EOF
{
  "mcpServers": {
    "gswiki": {
      "type": "http",
      "url": "${URL}"
    }
  }
}
EOF
    ;;
  stdio)
    cat <<EOF
{
  "mcpServers": {
    "gswiki": {
      "command": "${BIN}",
      "args": ["mcp", "--root", "${DATA}"]
    }
  }
}
EOF
    ;;
  *)
    cat <<EOF
GS Wiki MCP 接入信息（v${VERSION}）

HTTP MCP（推荐，DSH / Claude Code / WorkBuddy / Antigravity 通用）:
  ${URL}

stdio MCP（harness 只支持子进程模式时）:
  ${BIN} mcp --root ${DATA}

先确保服务已运行:
  ${BIN} up --root ${DATA}
  ${BIN} status --root ${DATA}

具体配置用:
  $0 claude   # Claude Code 命令
  $0 json     # mcpServers JSON
  $0 stdio    # stdio JSON
EOF
    ;;
esac
