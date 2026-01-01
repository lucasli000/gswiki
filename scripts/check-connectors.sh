#!/usr/bin/env bash
# 防漂移：connectors/ 下的实例是 `gswiki connector init` 的生成物。
# 重新生成到临时目录并逐文件比对，任何不一致都说明模板或实例被单边改过。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${ROOT}/target/debug/gswiki"
[ -x "$BIN" ] || cargo build -p gswiki --quiet

check() {
  local harness="$1" lang="$2" dir="$3"
  local tmp
  tmp="$(mktemp -d)"
  "$BIN" connector init --harness "$harness" --lang "$lang" --out "$tmp" >/dev/null
  for f in "$dir"/*; do
    local name
    name="$(basename "$f")"
    [ "$name" = "README.md" ] && continue   # 实例 README 是手写说明，非生成物
    [[ "$name" == __pycache__ ]] && continue
    [ -f "$tmp/$name" ] || { echo "drift: $dir/$name 不在脚手架产物中"; exit 1; }
    cmp -s "$f" "$tmp/$name" || { echo "drift: $dir/$name 与脚手架输出不一致"; exit 1; }
  done
  rm -rf "$tmp"
}

check antigravity python connectors/antigravity-python
check orca typescript connectors/orca-typescript
echo "connectors in sync with scaffold templates"
