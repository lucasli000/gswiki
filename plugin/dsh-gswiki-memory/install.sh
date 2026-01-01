#!/usr/bin/env bash
# Install the GS Wiki memory bridge into the DSH profile in shadow mode (default).
# Shadow mode only writes /tmp/dsh-runtime/gswiki-memory.jsonl; it does not touch prompts.
set -euo pipefail

MODE="${GSWIKI_BRIDGE_MODE:-shadow}"
PROFILE="${DSH_PROFILE:-desktop}"
SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROFILE_DIR="${HOME}/.dsh/profiles/${PROFILE}"
TARGET_DIR="${PROFILE_DIR}/plugins/dsh-gswiki-memory"
BACKUP_DIR="${TARGET_DIR}.backup.$(date +%Y%m%d-%H%M%S)"

if [[ ! -d "${PROFILE_DIR}" ]]; then
  echo "DSH profile not found: ${PROFILE_DIR}" >&2
  exit 1
fi

echo "Installing dsh-gswiki-memory -> ${TARGET_DIR} (mode=${MODE})"
mkdir -p "${PROFILE_DIR}/plugins" "${PROFILE_DIR}/cordis.patch.d"
if [[ -d "${TARGET_DIR}" ]]; then
  mv "${TARGET_DIR}" "${BACKUP_DIR}"
  echo "backup: ${BACKUP_DIR}"
fi
cp -R "${SOURCE_DIR}" "${TARGET_DIR}"
rm -rf "${TARGET_DIR}/.git" "${TARGET_DIR}/test/node_modules" 2>/dev/null || true

echo "Registering profile dependency..."
python3 - "${PROFILE_DIR}/package.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path))
deps = data.setdefault("dependencies", {})
if deps.get("dsh-gswiki-memory") != "file:./plugins/dsh-gswiki-memory":
    deps["dsh-gswiki-memory"] = "file:./plugins/dsh-gswiki-memory"
    json.dump(data, open(path, "w"), indent=2, ensure_ascii=False)
    print("added dsh-gswiki-memory")
else:
    print("already declared")
PY
( cd "${PROFILE_DIR}" && CI=true pnpm install --no-frozen-lockfile >/dev/null 2>&1 ) \
  && echo "pnpm synced" || echo "WARNING: run pnpm install in ${PROFILE_DIR}"

echo "Writing loader entry (mode=${MODE})..."
cat > "${PROFILE_DIR}/cordis.patch.d/dsh-gswiki-memory.yml" <<YAML
# cordis.patch.d/dsh-gswiki-memory.yml — GS Wiki 记忆桥装载行（安装脚本生成）
- id: gswiki-memory
  name: dsh-gswiki-memory
  config:
    enabled: true
    mode: ${MODE}
    url: http://127.0.0.1:18092
    inject:
      enabled: true
      maxChars: 1200
      memoryLimit: 3
    review:
      enabled: true
      maxDue: 2
    deposit:
      enabled: false
YAML

echo "Adding managed include block..."
python3 - "${PROFILE_DIR}/cordis.patch.yml" <<'PY'
import pathlib, sys
path = pathlib.Path(sys.argv[1])
text = path.read_text() if path.exists() else ""
if "# >>> dsh-gswiki-memory (managed) >>>" in text:
    print("managed block already present")
else:
    block = """
# >>> dsh-gswiki-memory (managed) >>>
- insert:
    - id: patchd-gswiki-memory
      name: '@deepseek-ai/cordis-plugin-include'
      config:
        path: ./cordis.patch.d/dsh-gswiki-memory.yml
# <<< dsh-gswiki-memory (managed) <<<
"""
    path.write_text(text + block)
    print("managed block added")
PY

echo "Installed. Shadow logs: /tmp/dsh-runtime/gswiki-memory.jsonl"
echo "Allowlist mode fails closed until inject.allowlistFile is configured in the loader."
echo "Cutover: set mode: active in ${PROFILE_DIR}/cordis.patch.d/dsh-gswiki-memory.yml and disable memory-palace."
