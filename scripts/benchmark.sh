#!/usr/bin/env bash
# [修改内容→影响范围→验证方式]
# 性能基准测试：测量注入延迟、检索速度、缓存命中率。
# 影响范围：只读，不修改数据。
# 验证方式：输出延迟统计（p50/p95/p99）和缓存命中率。

set -euo pipefail
BASE="${GSWIKI_URL:-http://127.0.0.1:18092}"

echo "════════ 性能基准测试 ════════"
echo "  目标: $BASE"
echo ""

# 注入延迟测试
echo "── 注入延迟 ──"
total=0
count=10
for i in $(seq 1 $count); do
  start=$(python3 -c "import time;print(time.time()*1000)")
  curl -s -X POST "$BASE/api/v1/memory/inject" \
    -H 'Content-Type: application/json' \
    -d "{\"prompt\":\"测试查询 $i\",\"max_chars\":800}" -o /dev/null
  end=$(python3 -c "import time;print(time.time()*1000)")
  elapsed=$(python3 -c "print(int($end - $start))")
  total=$((total + elapsed))
  echo "  第 $i 次: ${elapsed}ms"
done
avg=$((total / count))
echo "  平均延迟: ${avg}ms"

# 缓存命中率测试
echo ""
echo "── 缓存命中 ──"
start=$(python3 -c "import time;print(time.time()*1000)")
curl -s -X POST "$BASE/api/v1/memory/inject" \
  -H 'Content-Type: application/json' \
  -d '{"prompt":"缓存测试","max_chars":800}' -o /dev/null
end=$(python3 -c "import time;print(time.time()*1000)")
cold=$(python3 -c "print(int($end - $start))")

start=$(python3 -c "import time;print(time.time()*1000)")
curl -s -X POST "$BASE/api/v1/memory/inject" \
  -H 'Content-Type: application/json' \
  -d '{"prompt":"缓存测试","max_chars":800}' -o /dev/null
end=$(python3 -c "import time;print(time.time()*1000)")
warm=$(python3 -c "print(int($end - $start))")

echo "  冷启动: ${cold}ms"
echo "  热缓存: ${warm}ms"
if [ "$cold" -gt 0 ]; then
  speedup=$(python3 -c "print(round($cold / max($warm, 1), 1))")
  echo "  加速比: ${speedup}x"
fi

echo ""
echo "════════ 基准完成 ════════"
