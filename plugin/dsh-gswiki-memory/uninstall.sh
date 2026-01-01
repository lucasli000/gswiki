#!/usr/bin/env bash
# Remove the GS Wiki memory bridge from the DSH profile (leaves gswiki and data intact).
set -euo pipefail
PROFILE="${DSH_PROFILE:-desktop}"
PROFILE_DIR="${HOME}/.dsh/profiles/${PROFILE}"
TARGET_DIR="${PROFILE_DIR}/plugins/dsh-gswiki-memory"

python3 - "${PROFILE_DIR}/cordis.patch.yml" <<'PY'
import pathlib, re, sys
path = pathlib.Path(sys.argv[1])
if not path.exists():
    raise SystemExit(0)
text = path.read_text()
pattern = re.compile(r"\n*# >>> dsh-gswiki-memory \(managed\) >>>.*?# <<< dsh-gswiki-memory \(managed\) <<<\n", re.DOTALL)
text = pattern.sub("", text)
path.write_text(text)
print("removed managed include block")
PY
rm -f "${PROFILE_DIR}/cordis.patch.d/dsh-gswiki-memory.yml"
rm -rf "${TARGET_DIR}"
python3 - "${PROFILE_DIR}/package.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path))
if data.get("dependencies", {}).pop("dsh-gswiki-memory", None) is not None:
    json.dump(data, open(path, "w"), indent=2, ensure_ascii=False)
    print("removed dependency")
PY
echo "Uninstalled; data and gswiki plugin untouched."
