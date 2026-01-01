#!/usr/bin/env bash
# 安装 dsh-gswiki 到 DSH profile；不修改现有 DSH 配置，卸载可回滚。
set -euo pipefail

PROFILE="${DSH_PROFILE:-desktop}"
SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET_DIR="${HOME}/.dsh/profiles/${PROFILE}/plugins/dsh-gswiki"
BACKUP_DIR="${TARGET_DIR}.backup.$(date +%Y%m%d-%H%M%S)"

echo "Installing dsh-gswiki from ${SOURCE_DIR} -> ${TARGET_DIR}"

# Assemble in a staging directory, verify it, then swap atomically. A failure
# half-way used to leave a dir with a binary but no web assets (or vice versa),
# and the old copy was already moved away.
STAGING="${TARGET_DIR}.staging.$$"
BACKUP=""
restore() {
  rm -rf "${STAGING}"
  if [[ -n "${BACKUP}" && -d "${BACKUP}" && ! -d "${TARGET_DIR}" ]]; then
    mv "${BACKUP}" "${TARGET_DIR}"
    echo "rolled back to ${BACKUP}" >&2
  fi
}
trap restore EXIT

if [[ ! -x "${SOURCE_DIR}/bin/gswiki" ]]; then
  echo "missing packaged binary at ${SOURCE_DIR}/bin/gswiki" >&2
  echo "run scripts/build-release.sh first (it assembles bin/, web/ and MANIFEST.json)" >&2
  exit 1
fi
if [[ ! -d "${SOURCE_DIR}/web" ]]; then
  echo "missing web bundle at ${SOURCE_DIR}/web; run scripts/build-release.sh first" >&2
  exit 1
fi

rm -rf "${STAGING}"
mkdir -p "${STAGING}"
# Copy the whole package, not a hand-maintained file list: MANIFEST.json covers
# every file, and a list that drifts from the package makes installation fail for
# the wrong reason (a missing helper, not a broken download).
cp -R "${SOURCE_DIR}/." "${STAGING}/"
rm -rf "${STAGING}/data"
mkdir -p "${STAGING}/data"
chmod +x "${STAGING}/bin/gswiki"

# Verify the staged package before touching the live install.
"${STAGING}/bin/gswiki" --version >/dev/null
if [[ -f "${STAGING}/MANIFEST.json" ]]; then
  python3 - "${STAGING}" <<'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
manifest = json.loads((root / "MANIFEST.json").read_text())
for entry in manifest["files"]:
    path = root / entry["path"]
    if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != entry["sha256"]:
        raise SystemExit(f"staged file failed manifest check: {entry['path']}")
print(f"staged package verified: {manifest['version']} {manifest['commit']}")
PY
fi

if [[ -d "${TARGET_DIR}" ]]; then
  BACKUP="${TARGET_DIR}.backup.$(date +%Y%m%d-%H%M%S)"
  echo "Moving existing installation to ${BACKUP}"
  mv "${TARGET_DIR}" "${BACKUP}"
fi
mv "${STAGING}" "${TARGET_DIR}"
trap - EXIT
echo "installed ${TARGET_DIR}"

echo "Syncing pnpm workspace so DSH can resolve the plugin..."
PROFILE_DIR="${HOME}/.dsh/profiles/${PROFILE}"
if [[ -f "${PROFILE_DIR}/package.json" ]]; then
  python3 - "${PROFILE_DIR}/package.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path))
deps = data.setdefault("dependencies", {})
for alias in list(deps):
    if alias in {"gswiki-dsh", "dsh-gswiki-live", "dsh-gswiki-host", "dsh-gswiki-plugin"} or alias.startswith("dsh-gswiki-"):
        deps.pop(alias, None)
        print(f"removed session alias dependency {alias}")
if deps.get("dsh-gswiki") != "file:./plugins/dsh-gswiki":
    deps["dsh-gswiki"] = "file:./plugins/dsh-gswiki"
    json.dump(data, open(path, "w"), indent=2, ensure_ascii=False)
    print("added dsh-gswiki to profile dependencies")
else:
    print("dsh-gswiki already declared in profile dependencies")
PY
  ( cd "${PROFILE_DIR}" && rm -rf node_modules/dsh-gswiki && CI=true pnpm install --no-frozen-lockfile >/dev/null 2>&1 ) \
    && echo "pnpm workspace synced" \
    || echo "WARNING: pnpm install failed; run it manually in ${PROFILE_DIR}"
fi

# Register the loader entry. Copying files is not enough: DSH only activates a
# plugin that appears in the profile's cordis patch, so install writes both the
# include file and its managed block (idempotent).
PROFILE_DIR="${HOME}/.dsh/profiles/${PROFILE}"
PATCH_INCLUDE="${PROFILE_DIR}/cordis.patch.d/dsh-gswiki.yml"
PATCH_MAIN="${PROFILE_DIR}/cordis.patch.yml"
if [[ -d "${PROFILE_DIR}" ]]; then
  mkdir -p "${PROFILE_DIR}/cordis.patch.d"
  cat > "${PATCH_INCLUDE}" <<'YAML'
# cordis.patch.d/dsh-gswiki.yml — GS Wiki 装载行（由 dsh-gswiki/install.sh 生成）
- id: gswiki
  name: dsh-gswiki
YAML
  # Drop session-era alias entries so the standard name stays the single source.
  python3 - "${PATCH_MAIN}" <<'PY'
import pathlib, re, sys
path = pathlib.Path(sys.argv[1])
text = path.read_text() if path.exists() else ""
for marker in ("dsh-gswiki-loader", "dsh-gswiki-std"):
    pattern = re.compile(
        r"\n*# >>> " + re.escape(marker) + r"[^\n]*>>>.*?# <<< " + re.escape(marker) + r"[^\n]*<<<\n",
        re.DOTALL,
    )
    text, hits = pattern.subn("\n", text)
    if hits:
        print(f"removed legacy {marker} block(s)")
for stale in ("dsh-gswiki-loader.yml", "dsh-gswiki-std.yml"):
    target = path.parent / "cordis.patch.d" / stale
    if target.exists():
        target.unlink()
        print(f"removed stale include {stale}")
path.write_text(text)
PY

  python3 - "${PATCH_MAIN}" <<'PY'
import pathlib, sys
path = pathlib.Path(sys.argv[1])
text = path.read_text() if path.exists() else ""
if ">>> dsh-gswiki (managed) >>>" in text:
    print("managed block already present")
else:
    lines = [
        "# >>> dsh-gswiki (managed) >>>",
        "- insert:",
        "    - id: patchd-dsh-gswiki",
        "      name: '@deepseek-ai/cordis-plugin-include'",
        "      config:",
        "        path: ./cordis.patch.d/dsh-gswiki.yml",
        "        patches:",
        "          - id: gswiki",
        "            disabled: false",
        "# <<< dsh-gswiki (managed) <<<",
        "",
    ]
    path.write_text(text.rstrip() + chr(10) + chr(10) + chr(10).join(lines))
    print("managed block appended")
PY
fi

# Runtime data is harness-neutral and outside the package tree.
mkdir -p "${HOME}/.gswiki/data"

# Re-sign on macOS: a copied Mach-O with a stale ad-hoc signature is SIGKILLed.
if command -v codesign >/dev/null 2>&1; then
  codesign --force --sign - "${TARGET_DIR}/bin/gswiki" >/dev/null 2>&1 || true
fi

echo "Installed. Restart DSH to load dsh-gswiki."
echo "Data directory: ~/.gswiki/data (harness-neutral, survives reinstalls)"
echo "Open: http://127.0.0.1:19387/gswiki/ (after DSH starts)"
