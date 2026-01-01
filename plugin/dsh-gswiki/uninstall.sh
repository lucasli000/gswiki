#!/usr/bin/env bash
# 卸载 dsh-gswiki：停止服务、移除 DSH 装载条目和插件目录；可选保留数据。
set -euo pipefail

PROFILE="${DSH_PROFILE:-desktop}"
PROFILE_DIR="${HOME}/.dsh/profiles/${PROFILE}"
TARGET_DIR="${PROFILE_DIR}/plugins/dsh-gswiki"
PATCH_INCLUDE="${PROFILE_DIR}/cordis.patch.d/dsh-gswiki.yml"
PATCH_MAIN="${PROFILE_DIR}/cordis.patch.yml"
KEEP_DATA=1
[[ "${1:-}" == "--purge-data" ]] && KEEP_DATA=0

echo "Uninstalling dsh-gswiki from profile ${PROFILE}"

# Stop the background service. The pid file alone is not proof of ownership: a stale
# file plus pid reuse would SIGTERM an innocent process, so verify the command line
# is actually gswiki before signalling. Any real gswiki serve (manual or plugin-
# spawned) shares this pid file and is stopped here — that is the intended semantics.
if [[ -f "${HOME}/.gswiki/data/gswiki.pid" ]]; then
  read -r pid < "${HOME}/.gswiki/data/gswiki.pid" || true
  if [[ -n "${pid:-}" ]] && kill -0 "${pid}" 2>/dev/null; then
    cmd="$(ps -p "${pid}" -o command= 2>/dev/null || true)"
    if [[ "${cmd}" == *gswiki* ]]; then
      echo "Stopping background service (pid ${pid})"
      kill -TERM "${pid}" 2>/dev/null || true
    else
      echo "WARNING: pid ${pid} is not a gswiki process (${cmd:-unknown}); leaving it alone"
    fi
  fi
  rm -f "${HOME}/.gswiki/data/gswiki.pid"
fi

# Remove the managed block, keeping every other plugin untouched.
if [[ -f "${PATCH_MAIN}" ]]; then
  python3 - "${PATCH_MAIN}" <<'PY'
import pathlib, re, sys
path = pathlib.Path(sys.argv[1])
text = path.read_text()
pattern = re.compile(
    r"\n*# >>> dsh-gswiki \(managed\) >>>.*?# <<< dsh-gswiki \(managed\) <<<\n",
    re.DOTALL,
)
updated, count = pattern.subn("\n", text)
if count:
    path.write_text(updated.rstrip() + "\n")
    print(f"removed {count} managed block(s)")
else:
    print("no managed block found")
PY
fi

rm -f "${PATCH_INCLUDE}"
echo "removed include file"

if [[ -d "${TARGET_DIR}" ]]; then
  BACKUP_DIR="${TARGET_DIR}.removed.$(date +%Y%m%d-%H%M%S)"
  mv "${TARGET_DIR}" "${BACKUP_DIR}"
  echo "plugin directory moved to ${BACKUP_DIR}"
fi

# Drop the dependency so pnpm stops resolving the package.
if [[ -f "${PROFILE_DIR}/package.json" ]]; then
  python3 - "${PROFILE_DIR}/package.json" <<'PY'
import json, sys
path = sys.argv[1]
data = json.load(open(path))
deps = data.get("dependencies", {})
removed = [key for key in list(deps) if key in {"dsh-gswiki", "gswiki-dsh", "dsh-gswiki-live"}
           or key.startswith("dsh-gswiki-") or key == "dsh-gswiki-host" or key == "dsh-gswiki-plugin"]
for key in removed:
    deps.pop(key, None)
if removed:
    json.dump(data, open(path, "w"), indent=2, ensure_ascii=False)
    print("removed dependencies:", ", ".join(removed))
else:
    print("no gswiki dependency found")
PY
  ( cd "${PROFILE_DIR}" && CI=true pnpm install --no-frozen-lockfile >/dev/null 2>&1 ) \
    && echo "pnpm workspace synced" \
    || echo "WARNING: run pnpm install manually in ${PROFILE_DIR}"
fi

if [[ "${KEEP_DATA}" == "1" ]]; then
  echo "Knowledge data kept at ~/.gswiki/data (delete manually with --purge-data)"
else
  echo "WARNING: --purge-data requested; remove ~/.gswiki/data yourself after verifying backups"
fi

echo "Restart DSH to finish uninstalling."
