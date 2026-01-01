#!/usr/bin/env bash
# Health watchdog: consume /health and /health/metrics, exit non-zero on trouble.
#
# 指标不告警等于没采集。服务侧的 alerts 数组只点名越线路由，
# 谁来「看到」它靠本脚本：cron、launchd 或人工定期跑。
#
# 退出码：0 健康；1 降级（有警告但服务可用）；2 宕机/不可用。
# 用法：scripts/check-health.sh [base-url]   默认 http://127.0.0.1:18092
set -uo pipefail

BASE="${1:-http://127.0.0.1:18092}"
WARNINGS=()

HEALTH="$(curl -sf -m 5 "${BASE}/api/v1/health" 2>/dev/null)" || {
  echo "DOWN: ${BASE} 不可达或 /health 非 200"
  exit 2
}

read -r STATUS DATABASE <<<"$(HEALTH="${HEALTH}" python3 -c "
import json, os
d = json.loads(os.environ['HEALTH'])
print(d.get('status', '?'), d.get('database', '?'))
")"
[[ "${DATABASE}" == "ready" ]] || { echo "DOWN: database=${DATABASE}"; exit 2; }

# bash 3.2（macOS 自带）没有 mapfile，用 while-read 收集。
while IFS= read -r line; do
  [[ -n "${line}" ]] && WARNINGS+=("${line}")
done < <(HEALTH="${HEALTH}" python3 - <<'PY'
import json, os
d = json.loads(os.environ["HEALTH"])
jobs = d.get("jobs") or {}
if jobs.get("failed", 0) > 0:
    print(f"jobs.failed={jobs['failed']}（last: {d.get('last_failed_job')}）")
outbox = d.get("outbox") or {}
if outbox.get("dead", 0) > 0:
    print(f"outbox.dead={outbox['dead']}（死信不会自动重试，需人工处理）")
lag = (outbox.get("canonical_commit") or 0) - (outbox.get("watermark") or 0)
if lag > 100:
    print(f"投影滞后 {lag} 个 commit（检索结果可能偏旧）")
latest = (d.get("eval") or {}).get("latest_run") or {}
if (latest.get("leak_rate") or 0) > 0:
    print(f"最近评测 run {latest.get('run_id')} 泄漏率 {latest['leak_rate']}")
PY
)

# metrics 的 alerts 数组：新二进制才有，旧版本端点没有该字段时静默跳过。
METRICS="$(curl -sf -m 5 "${BASE}/api/v1/health/metrics" 2>/dev/null || true)"
if [[ -n "${METRICS}" ]]; then
  while IFS= read -r alert; do
    [[ -n "${alert}" ]] && WARNINGS+=("metrics: ${alert}")
  done < <(METRICS="${METRICS}" python3 - <<'PY'
import json, os
try:
    alerts = json.loads(os.environ["METRICS"]).get("alerts") or []
except json.JSONDecodeError:
    alerts = []
for a in alerts:
    if isinstance(a, dict):
        print(a.get("route") or a)
    else:
        print(a)
PY
)
fi

if [[ ${#WARNINGS[@]} -eq 0 ]]; then
  echo "OK: status=${STATUS} database=${DATABASE}（${BASE}）"
  exit 0
fi
echo "DEGRADED（${#WARNINGS[@]} 项）:"
printf '  - %s\n' "${WARNINGS[@]}"
exit 1
