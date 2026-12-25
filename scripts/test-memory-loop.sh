#!/usr/bin/env bash
# 端到端记忆链路实测：注入 → 学习 → 沉淀 → 检索新沉淀 → 排重 → 复习。
# 用 debug 二进制起临时实例（合成 showcase 库），全程 MSP/HTTP 线协议，
# 覆盖单元测试够不着的层：路由、鉴权、JSON 编解码、跨进程状态。
# 用法: scripts/test-memory-loop.sh（CI 在 security matrix 之后调用）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${ROOT}/target/debug/gswiki"
PORT=18096
BASE="http://127.0.0.1:${PORT}"
WORK="$(mktemp -d)"
DATA="${WORK}/data"
LOG="${WORK}/server.log"

cleanup() {
  [[ -f "${DATA}/gswiki.pid" ]] && kill "$(cat "${DATA}/gswiki.pid")" 2>/dev/null || true
  rm -rf "${WORK}"
}
trap cleanup EXIT

[[ -x "${BIN}" ]] || { echo "build first: cargo build -p gswiki"; exit 1; }

"${BIN}" showcase --root "${DATA}" >/dev/null
"${BIN}" serve --root "${DATA}" --listen "127.0.0.1:${PORT}" >"${LOG}" 2>&1 &
for _ in $(seq 1 50); do
  curl -sf "${BASE}/api/v1/health" >/dev/null 2>&1 && break
  sleep 0.2
done
TOKEN="$(cat "${DATA}/owner.token")"

msp() { # msp <session> <event> <payload-json>
  curl -sf -X POST "${BASE}/api/v1/msp" \
    -H "content-type: application/json" -H "authorization: Bearer ${TOKEN}" \
    -d "{\"protocol\":\"msp/1\",\"harness\":\"e2e\",\"session_id\":\"$1\",\"agent_id\":\"e2e\",\"event\":\"$2\",\"payload\":$3}"
}

fail() { echo "FAIL: $1"; exit 1; }

# 1. 注入：query 命中 showcase 概念
INJECTED=$(msp sess-1 context.request '{"prompt":"高斯泼溅 视觉投影 概念","memory_limit":3,"due_limit":2}')
echo "${INJECTED}" | python3 -c "
import json,sys
r = json.load(sys.stdin)['result']
assert r['should_inject'], 'should_inject false'
ids = [h['knowledge_id'] for h in r['hits']]
assert 'kno_showcase_gaussian' in ids, ids
assert r['injection'].startswith('[GS Wiki'), 'injection missing header'
print('1. 注入 OK:', len(ids), '条命中')
"

# 2. 学习：失败信号落暂存区
LEARN=$(msp sess-1 signal.failure '{"task":"验证记忆链路","action":"把检索路由配错","result":"检索返回空，根因是索引未预热","correction":"启动时先 ensure_index 再绑端口"}')
echo "${LEARN}" | python3 -c "
import json,sys
r = json.load(sys.stdin)['result']
assert r['queued'], 'not queued'
assert r['captured_id'], 'no captured_id'
assert r['memory_kind'] == 'episodic', r['memory_kind']
print('2. 学习 OK: captured', r['captured_id'][:8], '(episodic)')
"

# 3. 沉淀：结算把暂存区转成可检索对象
SETTLE=$(msp sess-1 lifecycle.end '{"reason":"turn-stopping"}')
echo "${SETTLE}" | python3 -c "
import json,sys
r = json.load(sys.stdin)['result']
assert r['flushed'] >= 1, r['flushed']
print('3. 沉淀 OK: flushed =', r['flushed'])
"

# 4. 检索新沉淀：换会话查刚记的教训，必须精确命中刚晋升对象且排第一
PROMOTED_ID=$(python3 -c 'import json,sys; r=json.loads(sys.argv[1])["result"]; print(r["promoted"][0])' "${SETTLE}")
RECALL=$(msp sess-2 context.request '{"prompt":"检索 索引 预热 路由","memory_limit":3}')
PROMOTED_ID="${PROMOTED_ID}" python3 -c "
import json,os,sys
r = json.loads(sys.argv[1])['result']
hits = r['hits']
expected = os.environ['PROMOTED_ID']
assert hits and hits[0]['knowledge_id'] == expected, [(h['knowledge_id'], h['kind']) for h in hits]
assert hits[0]['kind'] in ('assertion', 'topic', 'concept'), hits[0]['kind']
print('4. 新沉淀可检索 OK:', hits[0]['knowledge_id'], hits[0]['kind'])
" "${RECALL}"

# 5. 排重：exclude 排除首轮命中项后不得再出现
EXCL=$(msp sess-1 context.request '{"prompt":"高斯泼溅 视觉投影 概念","memory_limit":3,"exclude":["kno_showcase_gaussian","kno_showcase_canonical"]}')
echo "${EXCL}" | python3 -c "
import json,sys
r = json.load(sys.stdin)['result']
ids = [h['knowledge_id'] for h in r['hits']]
assert 'kno_showcase_gaussian' not in ids and 'kno_showcase_canonical' not in ids, ids
print('5. exclude 排重 OK: 剩余', len(ids), '条')
"

# 6. 复习：SM2 评分落排期（quality=3 → 1 天后到期，当前 due 队列应为空）
REVIEW=$(curl -sf -X POST "${BASE}/api/v1/memory/kno_showcase_gaussian/review" \
  -H "content-type: application/json" -H "authorization: Bearer ${TOKEN}" \
  -d '{"quality":3,"importance":0.8,"harness_id":"e2e"}')
echo "${REVIEW}" | python3 -c "
import json,sys
r = json.load(sys.stdin)
assert r['repetitions'] == 1 and r['interval_days'] == 1, r
assert r['due_at'] > r['last_reviewed_at'], 'due must be in the future'
print('6. 复习 OK: interval =', r['interval_days'], '天, ease =', round(r['ease'],2))
"
DUE=$(curl -sf "${BASE}/api/v1/memory/due?limit=5" -H "authorization: Bearer ${TOKEN}")
[[ "${DUE}" == "[]" ]] || fail "明日才到期的条目不应出现在 due 队列: ${DUE}"

echo "memory loop: all 6 steps passed"
