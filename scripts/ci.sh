#!/usr/bin/env bash
# Local CI gate: the same checks a clean clone must pass before packaging.
#
# Usage: scripts/ci.sh [--fast]
#   --fast  skip the slow Rust test suite (still runs fmt, clippy, web, plugin, eval)
#
# Network is only needed when web/node_modules or the plugin dependencies are
# missing (npm/pnpm install). Everything else runs against the checkout.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}" || exit 1
FAST=0
[[ "${1:-}" == "--fast" ]] && FAST=1

FAILURES=()
STEP_START=0
step() {
  STEP_START=$(date +%s)
  printf '\n== %s ==\n' "$1"
}
pass() {
  printf '   ok (%ss)\n' "$(( $(date +%s) - STEP_START ))"
}
fail() {
  printf '   FAILED: %s\n' "$1"
  FAILURES+=("$1")
}
run() {
  local label="$1"; shift
  if "$@"; then pass; else fail "${label}"; fi
}

step "rustfmt"
run "rustfmt" cargo fmt --all -- --check

step "clippy (-D warnings)"
run "clippy" cargo clippy --workspace --all-targets -- -D warnings

if [[ "${FAST}" == "0" ]]; then
  step "rust tests"
  run "rust tests" cargo test --workspace
fi

step "web build (tsc + vite)"
if [[ ! -d web/node_modules ]]; then
  ( cd web && npm ci --no-audit --no-fund )
fi
run "web build" bash -c 'cd web && npm run build'
run "web unit + DOM tests" bash -c 'cd web && npm test'

step "mcp adapter tests"
run "adapter tests" bash -c 'cd plugin/gswiki-mcp-adapter && npm test'

step "dsh plugin host + client smoke"
cargo build -q -p gswiki
# plugin/dsh-gswiki/web is a gitignored release bundle; keep smoke tests on the
# web/dist just built above so a clean checkout exercises the current assets.
mkdir -p plugin/dsh-gswiki/web
cp -R web/dist/. plugin/dsh-gswiki/web/
run "host smoke" node plugin/dsh-gswiki/test/host-smoke.mjs >/dev/null
run "client smoke" node plugin/dsh-gswiki/test/client-smoke.mjs >/dev/null

step "dsh memory bridge tests"
# The bridge is the memory injection path: a regression here silently stops every
# turn from seeing its memories, so it is tested in CI and not only on demand.
run "bridge tests" node --test plugin/dsh-gswiki-memory/test/bridge.test.mjs

step "security matrix (black box)"
run "security matrix" scripts/security-matrix.sh

step "pipeline certification (demo)"
# demo 重放 candidate/scene/reference-frame 全管线并校验审计态（certified）。
# 它是唯一覆盖这条链路的命令，不进 CI 就是无人调用的死代码。
DEMO_ROOT="$(mktemp -d)/demo"
run "demo certification" ./target/debug/gswiki demo --root "${DEMO_ROOT}"

step "memory loop (end-to-end MSP)"
# 六步线协议实测：注入/学习/沉淀/检索新沉淀/排重/复习。
# 单元测试覆盖不了路由、鉴权与跨进程状态，这一层是记忆闭环的回归保障。
run "memory loop" scripts/test-memory-loop.sh

step "sdk tests (python + typescript)"
run "python sdk tests" python3 -m unittest sdk/python/test_gswiki_msp.py
run "typescript sdk tests" node --experimental-strip-types --test sdk/typescript/test_gswiki_msp.ts

step "dependency duplicates"
run "dependency duplicates" scripts/check-dependencies.sh

step "connector drift"
run "connector drift" scripts/check-connectors.sh

step "license allowlist"
run "license check" python3 scripts/check-licenses.py

step "cargo-deny (if available)"
scripts/deny.sh

step "documented baseline (docs/STATUS.md)"
STATUS_OUT="$(mktemp)"
if scripts/render-status.sh > "${STATUS_OUT}" 2>/dev/null && diff -q docs/STATUS.md "${STATUS_OUT}" >/dev/null 2>&1; then
  pass
else
  fail "docs/STATUS.md is stale; run scripts/render-status.sh > docs/STATUS.md"
fi
rm -f "${STATUS_OUT}"

step "shellcheck (if available)"
if command -v shellcheck >/dev/null 2>&1; then
  run "shellcheck" shellcheck scripts/*.sh plugin/dsh-gswiki/*.sh
else
  printf '   skipped: shellcheck not installed\n'
fi

if [[ "${FAST}" == "0" ]]; then
  step "release package (build + manifest verify)"
  run "release package" scripts/build-release.sh
fi

step "version consistency"
  python3 scripts/check-version.py

step "eval contract on a fixture corpus"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
BIN="${ROOT}/target/debug/gswiki"
"${BIN}" init --root "${WORK}/data" >/dev/null
"${BIN}" import-docs --root "${WORK}/data" --path "${ROOT}/scripts/fixtures/eval" >/dev/null
if ! "${BIN}" eval-seed --root "${WORK}/data" --force >/dev/null 2>&1; then
  fail "eval seed"
else
  if "${BIN}" eval-gate --root "${WORK}/data" --limit 50 --tolerance 1.0 >/dev/null; then
    pass
  else
    fail "eval gate (leak or regression)"
  fi
fi
if "${BIN}" eval-bench --root "${WORK}/data" --limit 50 --p95-budget-ms 2000 >/dev/null; then
  pass
else
  fail "performance budget"
fi

printf '\n== summary ==\n'
if [[ ${#FAILURES[@]} -eq 0 ]]; then
  printf 'CI passed\n'
  exit 0
fi
printf 'CI failed: %s\n' "${FAILURES[*]}"
exit 1
