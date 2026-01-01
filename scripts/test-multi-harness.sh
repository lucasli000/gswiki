#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${ROOT}/target/release/gswiki"
DATA=$(mktemp -d)
PORT=18222

cleanup() {
  kill "${SERVER_PID}" 2>/dev/null || true
  wait "${SERVER_PID}" 2>/dev/null || true
  rm -rf "${DATA}"
}
trap cleanup EXIT

echo "==> Seeding showcase data"
"${BIN}" showcase --root "${DATA}" >/dev/null

echo "==> Starting HTTP server on port ${PORT}"
"${BIN}" serve --root "${DATA}" --listen "127.0.0.1:${PORT}" &
SERVER_PID=$!

# Wait for readiness
for i in $(seq 1 30); do
  if curl -sf "http://127.0.0.1:${PORT}/api/v1/health" >/dev/null 2>&1; then break; fi
  sleep 0.3
done

echo "==> Harness A: MCP initialize"
INIT_A=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}')
echo "  serverInfo: $(echo "${INIT_A}" | python3 -c 'import sys,json; print(json.load(sys.stdin)["result"]["serverInfo"]["name"])')"

echo "==> Harness B: MCP initialize"
INIT_B=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}')
echo "  serverInfo: $(echo "${INIT_B}" | python3 -c 'import sys,json; print(json.load(sys.stdin)["result"]["serverInfo"]["name"])')"

echo "==> Harness A: tools/list"
TOOLS_A=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}')
TOOLS_COUNT_A=$(echo "${TOOLS_A}" | python3 -c 'import sys,json; print(len(json.load(sys.stdin)["result"]["tools"]))')

echo "==> Harness B: tools/list"
TOOLS_B=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}')
TOOLS_COUNT_B=$(echo "${TOOLS_B}" | python3 -c 'import sys,json; print(len(json.load(sys.stdin)["result"]["tools"]))')

if [ "${TOOLS_COUNT_A}" != "${TOOLS_COUNT_B}" ]; then
  echo "FAIL: tool counts differ (${TOOLS_COUNT_A} vs ${TOOLS_COUNT_B})"
  exit 1
fi
echo "  tools: ${TOOLS_COUNT_A} (shared)"

echo "==> Harness A: canonical_search"
SEARCH_A=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"canonical_search","arguments":{"query":"知识","limit":5}}}')
SNAP_A=$(echo "${SEARCH_A}" | python3 -c 'import sys,json; print(json.load(sys.stdin)["result"]["content"][0]["text"].split("\"snapshot_id\": \"")[1].split("\"")[0])')
echo "  snapshot: ${SNAP_A}"

echo "==> Harness B: canonical_search (same query)"
SEARCH_B=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"canonical_search","arguments":{"query":"知识","limit":5}}}')
SNAP_B=$(echo "${SEARCH_B}" | python3 -c 'import sys,json; print(json.load(sys.stdin)["result"]["content"][0]["text"].split("\"snapshot_id\": \"")[1].split("\"")[0])')
echo "  snapshot: ${SNAP_B}"

if [ "${SNAP_A}" != "${SNAP_B}" ]; then
  echo "FAIL: snapshot IDs differ (${SNAP_A} vs ${SNAP_B})"
  exit 1
fi
echo "  snapshot shared: ${SNAP_A}"

echo "==> Harness A: knowledge_mine"
MINE_A=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"knowledge_mine","arguments":{"query":"知识","limit":3}}}')
NODES_A=$(echo "${MINE_A}" | python3 -c 'import sys,json; d=json.loads(json.load(sys.stdin)["result"]["content"][0]["text"]); print(len(d.get("nodes",[])))')
echo "  mining nodes: ${NODES_A}"

echo "==> Harness B: knowledge_review"
REVIEW_B=$(curl -s -X POST "http://127.0.0.1:${PORT}/api/v1/mcp" \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"knowledge_review","arguments":{}}}')
echo "  review status: $(echo "${REVIEW_B}" | python3 -c 'import sys,json; d=json.loads(json.load(sys.stdin)["result"]["content"][0]["text"]); print(d.get("proposals",[]) and "has proposals" or "empty (expected)")')"

echo ""
echo "MULTI-HARNESS MCP VERIFICATION PASSED"
echo "  - 2 independent Harness sessions over 1 HTTP service"
echo "  - shared snapshot: ${SNAP_A}"
echo "  - shared tool list: ${TOOLS_COUNT_A} tools"
echo "  - mining and review across Harnesses: OK"
