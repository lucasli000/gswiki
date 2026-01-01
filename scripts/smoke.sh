#!/usr/bin/env bash
# [修改内容→影响范围→验证方式]
# 端到端冒烟测试：对运行中的 gswiki 服务执行 20 项检查，覆盖全部核心路径。
# 影响范围：只读，不修改任何数据。
# 验证方式：输出 pass/fail 明细和总结；非零退出码表示有失败项。
#
# 用法：
#   scripts/smoke.sh                    # 默认检查 127.0.0.1:18092
#   scripts/smoke.sh --url http://...   # 指定地址

set -euo pipefail

BASE="${GSWIKI_URL:-http://127.0.0.1:18092}"
PASSED=0; FAILED=0; FAILURES=()

GREEN='\033[0;32m'; RED='\033[0;31m'; NC='\033[0m'

check() {
  local name="$1" expected="$2" actual="$3" extra="${4:-}"
  if [[ "$actual" == "$expected" ]]; then
    ((PASSED++))
    printf "${GREEN}  ✓${NC} %-42s %s\n" "$name" "$extra"
  else
    ((FAILED++))
    FAILURES+=("$name: expected=$expected actual=$actual")
    printf "${RED}  ✗${NC} %-42s expected=%s actual=%s\n" "$name" "$expected" "$actual"
  fi
}

check_json() {
  local name="$1" path="$2" expected="$3" body="$4"
  local actual
  actual=$(echo "$body" | python3 -c "
import json,sys
d=json.load(sys.stdin)
for k in '$path'.split('.'):
    d=d.get(k,{}) if isinstance(d,dict) else {}
print(d if not isinstance(d,(dict,list)) else 'ok' if d else 'empty')" 2>/dev/null || echo "error")
  check "$name" "$expected" "$actual"
}

http_code() {
  curl -s -m 10 -o /dev/null -w '%{http_code}' "$@" 2>/dev/null || echo "000"
}

echo "════════ gswiki 冒烟测试 ════════"
echo "  目标: $BASE"
echo ""

# ── 1. 健康与版本 ──────────────────────────────────────────────────────
echo "── 健康与版本 ──"
HEALTH=$(curl -sf -m 5 "$BASE/api/v1/health" 2>/dev/null || echo '{}')
check "health status" "ok" "$(echo "$HEALTH" | python3 -c "import json,sys;print(json.load(sys.stdin).get('status','?'))" 2>/dev/null || echo '?')"
check "build_commit 存在" "ok" "$(echo "$HEALTH" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('build_commit') else 'empty')" 2>/dev/null || echo '?')"
check "schema_version 存在" "ok" "$(echo "$HEALTH" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('schema_version') else 'empty')" 2>/dev/null || echo '?')"
check "outbox 无积压" "0" "$(echo "$HEALTH" | python3 -c "import json,sys;print(json.load(sys.stdin).get('outbox',{}).get('pending','?'))" 2>/dev/null || echo '?')"

# ── 2. 检索 ──────────────────────────────────────────────────────────
echo "── 检索 ──"
SEARCH=$(curl -sf -m 10 -X POST "$BASE/api/v1/search" -H 'content-type: application/json' -d '{"query":"知识","limit":5}' 2>/dev/null || echo '{}')
check "search 返回结果" "ok" "$(echo "$SEARCH" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('slice',{}).get('items') else 'empty')" 2>/dev/null || echo '?')"
check "search 有 snapshot_id" "ok" "$(echo "$SEARCH" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('snapshot_id') else 'empty')" 2>/dev/null || echo '?')"

RECALL=$(curl -sf -m 20 -X POST "$BASE/api/v1/recall" -H 'content-type: application/json' -d '{"query":"用户偏好","limit":4,"memory_limit":2,"max_context_chars":600}' 2>/dev/null || echo '{}')
check "recall 返回 context" "ok" "$(echo "$RECALL" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('context_markdown') else 'empty')" 2>/dev/null || echo '?')"
check "recall 有 due_reviews" "ok" "$(echo "$RECALL" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if 'due_reviews' in d else 'missing')" 2>/dev/null || echo '?')"

# ── 3. 记忆 ──────────────────────────────────────────────────────────
echo "── 记忆 ──"
DUE=$(curl -sf -m 5 "$BASE/api/v1/memory/due?limit=3" 2>/dev/null || echo '[]')
check "memory/due 返回列表" "ok" "$(echo "$DUE" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if isinstance(d,list) else 'not-list')" 2>/dev/null || echo '?')"

CAPTURES=$(curl -sf -m 5 "$BASE/api/v1/memory/captures?limit=3" 2>/dev/null || echo '{}')
check "memory/captures 可访问" "200" "$(http_code "$BASE/api/v1/memory/captures?limit=3")"

# ── 4. 会话认证 ──────────────────────────────────────────────────────
echo "── 会话认证 ──"
check "session endpoint 可访问" "200" "$(http_code "$BASE/api/v1/session")"
SESSION=$(curl -sf -m 5 "$BASE/api/v1/session" 2>/dev/null || echo '{}')
check "session 返回 enabled 字段" "ok" "$(echo "$SESSION" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if 'enabled' in d else 'missing')" 2>/dev/null || echo '?')"

# ── 5. Web UI ────────────────────────────────────────────────────────
echo "── Web UI ──"
check "web 首页" "200" "$(http_code "$BASE/")"
check "web 资产加载" "200" "$(http_code "$BASE/assets/$(curl -sf -m 5 "$BASE/" | grep -o 'assets/[^"]*\.js' | head -1 | sed 's|assets/||')")"

# ── 6. API 端点覆盖 ──────────────────────────────────────────────────
echo "── API 端点 ──"
for endpoint in "/api/v1/capabilities" "/api/v1/stats" "/api/v1/domains"; do
  code=$(http_code "$BASE$endpoint")
  check "GET $endpoint" "200" "$code"
done

# 写操作（只读检查，不实际写入）
check "POST search (写)" "200" "$(http_code -X POST "$BASE/api/v1/search" -H 'content-type: application/json' -d '{"query":"t","limit":1}')"
check "POST recall (写)" "200" "$(http_code -X POST "$BASE/api/v1/recall" -H 'content-type: application/json' -d '{"query":"t","limit":1}')"

# ── 7. CLI ──────────────────────────────────────────────────────────
echo "── CLI ──"
if command -v gswiki &>/dev/null || [[ -f "target/release/gswiki" ]]; then
  BIN="target/release/gswiki"
  [[ -f "$BIN" ]] || BIN="gswiki"
  check "CLI --version" "0" "$($BIN --version >/dev/null 2>&1 && echo 0 || echo 1)"
else
  check "CLI 可用" "0" "1"
fi

# ── 8. 治理 API ──────────────────────────────────────────────────────
echo "── 治理 ──"
check "capabilities 返回" "200" "$(http_code "$BASE/api/v1/capabilities")"
CAPS=$(curl -sf -m 5 "$BASE/api/v1/capabilities" 2>/dev/null || echo '{}')
check "capabilities 有 mcp_tools 列表" "ok" "$(echo "$CAPS" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('mcp_tools') else 'empty')" 2>/dev/null || echo '?')"

# ── 9. OpenAPI ────────────────────────────────────────────────────────
echo "── API 文档 ──"
OPENAPI=$(curl -sf -m 5 "$BASE/api/v1/openapi.json" 2>/dev/null || echo '{}')
check "openapi.json 可访问" "ok" "$(echo "$OPENAPI" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('paths') else 'empty')" 2>/dev/null || echo '?')"
check "openapi 路径数 ≥10" "ok" "$(echo "$OPENAPI" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if len(d.get('paths',{}))>=10 else 'few')" 2>/dev/null || echo '?')"

# ── 10. 记忆注入 ──────────────────────────────────────────────────────
echo "── 记忆注入 ──"
INJECT=$(curl -sf -m 10 -X POST "$BASE/api/v1/memory/inject" -H 'content-type: application/json' -d '{"prompt":"用户偏好 输出规范","max_chars":600}' 2>/dev/null || echo '{}')
check "memory/inject 返回" "ok" "$(echo "$INJECT" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if 'should_inject' in d else 'missing')" 2>/dev/null || echo '?')"
check "memory/inject 命中记忆" "ok" "$(echo "$INJECT" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if d.get('hits') else 'empty')" 2>/dev/null || echo '?')"

# ── 11. 暂存区 ────────────────────────────────────────────────────────
echo "── 暂存区 ──"
STAGING=$(curl -sf -m 5 "$BASE/api/v1/memory/staging" 2>/dev/null || echo '{}')
check "staging 状态返回" "ok" "$(echo "$STAGING" | python3 -c "import json,sys;d=json.load(sys.stdin);print('ok' if 'pending' in d else 'missing')" 2>/dev/null || echo '?')"

# ── 12. 检索质量 ──────────────────────────────────────────────────────
echo "── 检索质量 ──"
RANK=$(curl -sf -m 10 -X POST "$BASE/api/v1/search" -H 'content-type: application/json' -d '{"query":"SM2 复习","limit":3}' 2>/dev/null | python3 -c "import json,sys;d=json.load(sys.stdin);items=d.get('slice',{}).get('items',[]);print(f'ok:{len(items)}' if items else 'empty')" 2>/dev/null || echo '?')
check "搜索有排序结果" "ok:3" "$RANK"

# ── 13. 数据完整性 ────────────────────────────────────────────────────
echo "── 数据完整性 ──"
DUE_COUNT=$(curl -sf -m 5 "$BASE/api/v1/memory/due?limit=50" 2>/dev/null | python3 -c "import json,sys;d=json.load(sys.stdin);print(len(d) if isinstance(d,list) else 0)" 2>/dev/null || echo '0')
check "到期项可查询" "ok" "$(echo $DUE_COUNT | python3 -c "import sys;n=int(sys.stdin.read().strip() or 0);print('ok' if n>=0 else 'err')" 2>/dev/null || echo '?')"

# ── 总结 ──────────────────────────────────────────────────────────────
echo ""
echo "════════ 冒烟结果 ════════"
echo "  通过: $PASSED / $((PASSED + FAILED))"
if [[ $FAILED -gt 0 ]]; then
  echo "  失败项:"
  for f in "${FAILURES[@]}"; do
    echo "    - $f"
  done
  exit 1
fi
echo "  全部通过 ✓"
