#!/usr/bin/env bash
# Fail when `cargo tree -d` reports a duplicate crate that is not explicitly allowed.
#
# Duplicate versions are not automatically wrong, but they should be a decision:
# scripts/dependency-duplicates.txt lists the accepted ones with a reason.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"
ALLOW="${ROOT}/scripts/dependency-duplicates.txt"
[[ -f "${ALLOW}" ]] || { echo "missing ${ALLOW}"; exit 1; }

python3 - "${ALLOW}" <<'PY'
import re
import subprocess
import sys

allowlist = set()
for line in open(sys.argv[1]):
    line = line.split("#", 1)[0].strip()
    if line:
        allowlist.add(line)

output = subprocess.check_output(["cargo", "tree", "-d", "--workspace"], text=True)
duplicates = set()
for line in output.splitlines():
    # Duplicate roots are printed at column 0 as "crate v1.2.3".
    match = re.match(r"^([A-Za-z0-9_-]+) v([0-9][0-9A-Za-z.+-]*)$", line)
    if match:
        duplicates.add(match.group(1))

unexpected = sorted(duplicates - allowlist)
stale = sorted(allowlist - duplicates)
if stale:
    print(f"note: allowlisted duplicates no longer present: {', '.join(stale)}")
if unexpected:
    print("duplicate dependency versions not allowlisted:")
    for name in unexpected:
        print(f"  - {name}")
    print("add to scripts/dependency-duplicates.txt with a reason, or unify the dependency")
    sys.exit(1)
print(f"dependency duplicates ok ({len(duplicates)} allowlisted)")
PY
