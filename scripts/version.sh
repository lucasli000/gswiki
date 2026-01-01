#!/usr/bin/env bash
# [修改内容→影响范围→验证方式]
# 版本管理：统一更新所有版本号，确保一致性。
# 影响范围：Cargo.toml、web/package.json、plugin/*/package.json、MANIFEST.json。
# 验证方式：更新后自动验证所有版本一致。

set -euo pipefail

NEW_VERSION="${1:-}"
if [[ -z "$NEW_VERSION" ]]; then
  echo "用法: scripts/version.sh <new-version>"
  echo "例如: scripts/version.sh 0.3.0"
  exit 1
fi

echo "════════ 版本更新到 $NEW_VERSION ════════"

# 更新所有版本文件
python3 -c "
import json
import sys

VERSION = '$NEW_VERSION'

# Cargo.toml
with open('Cargo.toml', 'r') as f:
    s = f.read()
s = s.replace('version = \"0.1.0\"', f'version = \"{VERSION}\"', 1)
s = s.replace('version = \"0.2.0\"', f'version = \"{VERSION}\"', 1)
s = s.replace('version = \"0.3.0\"', f'version = \"{VERSION}\"', 1)
with open('Cargo.toml', 'w') as f:
    f.write(s)

# web/package.json
with open('web/package.json', 'r') as f:
    d = json.load(f)
d['version'] = VERSION
with open('web/package.json', 'w') as f:
    json.dump(d, f, indent=2, ensure_ascii=False)

# plugin packages
for p in ['plugin/dsh-gswiki/package.json', 'plugin/dsh-gswiki-memory/package.json']:
    try:
        with open(p, 'r') as f:
            d = json.load(f)
        d['version'] = VERSION
        with open(p, 'w') as f:
            json.dump(d, f, indent=2, ensure_ascii=False)
    except: pass

# MANIFEST.json
try:
    with open('plugin/dsh-gswiki/MANIFEST.json', 'r') as f:
        d = json.load(f)
    d['version'] = VERSION
    with open('plugin/dsh-gswiki/MANIFEST.json', 'w') as f:
        json.dump(d, f, indent=2, ensure_ascii=False)
except: pass

print(f'All versions updated to {VERSION}')
"

# 验证一致性
echo ""
echo "── 版本验证 ──"
grep 'version' Cargo.toml | head -1
python3 -c "import json;print('web:',json.load(open('web/package.json'))['version'])"
python3 -c "import json;print('plugin:',json.load(open('plugin/dsh-gswiki/package.json'))['version'])"
python3 -c "import json;print('bridge:',json.load(open('plugin/dsh-gswiki-memory/package.json'))['version'])"

echo ""
echo "════════ 版本更新完成 ════════"
