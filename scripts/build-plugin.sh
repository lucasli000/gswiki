#!/usr/bin/env bash
# Deprecated alias: kept because older docs and muscle memory call this name.
# The real builder is scripts/build-release.sh (manifest + normalized zip + verify).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec "${ROOT}/scripts/build-release.sh" "$@"
