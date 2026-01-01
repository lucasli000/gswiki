#!/usr/bin/env bash
# Optional supply-chain gate. cargo-deny is not vendored; this reports a skip
# instead of failing when the tool is unavailable (offline environments).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"
if ! command -v cargo-deny >/dev/null 2>&1; then
  echo "cargo-deny not installed; skipping (install: cargo install cargo-deny)"
  exit 0
fi
cargo deny --all-features check advisories bans licenses sources
