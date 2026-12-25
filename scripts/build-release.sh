#!/usr/bin/env bash
# Build a verifiable plugin package: release binary + web bundle + manifest + zip.
#
# Reproducibility contract: same commit + same toolchain (rust-toolchain.toml) +
# same lockfiles produce the same manifest. Zip timestamps are normalised so the
# archive itself does not depend on build time; `built_at` records the build.
# Set SOURCE_DATE_EPOCH to pin it (default: now).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"
PLUGIN="plugin/dsh-gswiki"
VERSION="$(python3 - <<'PY'
import re
text = open("Cargo.toml").read()
section = text.split("[workspace.package]", 1)[1]
match = re.search(r'version\s*=\s*"([^"]+)"', section)
print(match.group(1) if match else "0.0.0")
PY
)"
TARGET="$(rustc -vV | awk '/^host:/{print $2}')"
RUSTC="$(rustc -V)"
COMMIT="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
if git rev-parse --verify HEAD >/dev/null 2>&1 && ! git diff --quiet HEAD -- 2>/dev/null; then
  COMMIT="${COMMIT}-dirty"
fi
CARGO_LOCK_SHA="$(shasum -a 256 Cargo.lock | awk '{print $1}')"
WEB_LOCK_SHA="$(shasum -a 256 web/package-lock.json | awk '{print $1}')"
BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [[ -n "${SOURCE_DATE_EPOCH:-}" ]]; then
  BUILT_AT="$(date -u -r "${SOURCE_DATE_EPOCH}" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || echo "${BUILT_AT}")"
fi
STAMP="${SOURCE_DATE_EPOCH:-1704067200}" # 2024-01-01

echo "Building dsh-gswiki ${VERSION} (${COMMIT}) for ${TARGET}"

echo "== release binary =="
cargo build --release --locked -p gswiki

echo "== web bundle =="
if [[ ! -d web/node_modules ]]; then
  ( cd web && npm ci --no-audit --no-fund )
fi
( cd web && npm run build )

echo "== assemble plugin =="
rm -rf "${PLUGIN:?}/bin" "${PLUGIN:?}/web"
mkdir -p "${PLUGIN}/bin" "${PLUGIN}/web"
cp target/release/gswiki "${PLUGIN}/bin/gswiki"
chmod +x "${PLUGIN}/bin/gswiki"
cp -R web/dist/. "${PLUGIN}/web/"
cp LICENSE "${PLUGIN}/LICENSE"
if command -v codesign >/dev/null 2>&1; then
  # A copied Mach-O with a stale ad-hoc signature is killed by macOS on launch.
  codesign --force --sign - "${PLUGIN}/bin/gswiki" >/dev/null 2>&1 || true
fi
python3 scripts/third-party-notices.py > "${PLUGIN}/THIRD_PARTY_NOTICES.md" 2>/dev/null

echo "== manifest =="
python3 scripts/package-manifest.py \
  --dir "${PLUGIN}" \
  --output "${PLUGIN}/MANIFEST.json" \
  --version "${VERSION}" \
  --commit "${COMMIT}" \
  --target "${TARGET}" \
  --rustc "${RUSTC}" \
  --cargo-lock-sha256 "${CARGO_LOCK_SHA}" \
  --web-lock-sha256 "${WEB_LOCK_SHA}" \
  --built-at "${BUILT_AT}"

echo "== zip (normalised timestamps) =="
mkdir -p dist
SAFE_TARGET="${TARGET//\//-}"
ZIP="dist/dsh-gswiki-v${VERSION}-${SAFE_TARGET}.zip"
rm -f "${ZIP}" "${ZIP}.sha256"
find "${PLUGIN}" -exec touch -t "$(date -u -r "${STAMP}" +%Y%m%d%H%M 2>/dev/null || echo 202401010000)" {} +
# -X strips extra attributes; fixed mtimestamps make the archive deterministic.
( cd "${ROOT}" && zip -X -q -r "${ZIP}" "${PLUGIN}" )
shasum -a 256 "${ZIP}" | tee "${ZIP}.sha256"

echo "== verify =="
scripts/verify-package.sh "${ZIP}"

echo
echo "Packaged: ${ZIP}"
echo "Manifest: ${PLUGIN}/MANIFEST.json"
