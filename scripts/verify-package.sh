#!/usr/bin/env bash
# Verify a packaged zip: manifest present, every file hash matches, binary runs.
set -euo pipefail
ZIP="${1:?usage: verify-package.sh <zip>}"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
unzip -q "${ZIP}" -d "${WORK}"
PLUGIN_DIR="$(find "${WORK}" -maxdepth 3 -type d -name dsh-gswiki | head -1)"
[[ -n "${PLUGIN_DIR}" ]] || { echo "no dsh-gswiki directory in ${ZIP}"; exit 1; }
[[ -f "${PLUGIN_DIR}/MANIFEST.json" ]] || { echo "missing MANIFEST.json"; exit 1; }
python3 - "${PLUGIN_DIR}" <<'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
manifest = json.loads((root / "MANIFEST.json").read_text())
failures = []
for entry in manifest["files"]:
    path = root / entry["path"]
    if not path.is_file():
        failures.append(f"missing {entry['path']}")
        continue
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    if digest != entry["sha256"]:
        failures.append(f"hash mismatch {entry['path']}")
if failures:
    print("package verification failed:")
    print("\n".join(failures[:20]))
    sys.exit(1)
print(f"package verified: {manifest['version']} {manifest['commit']} ({len(manifest['files'])} files)")
PY
if [[ -x "${PLUGIN_DIR}/bin/gswiki" ]]; then
  "${PLUGIN_DIR}/bin/gswiki" --version >/dev/null
  echo "binary runs"
fi
