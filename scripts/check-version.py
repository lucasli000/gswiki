#!/usr/bin/env python3
"""版本一致性检查"""
import json, sys

versions = set()
try:
    with open('Cargo.toml') as f:
        for line in f:
            if 'version = ' in line and 'edition' not in line:
                versions.add(line.split('"')[1])
                break
except: pass
for p in ['web/package.json', 'plugin/dsh-gswiki/package.json', 'plugin/dsh-gswiki-memory/package.json']:
    try:
        versions.add(json.load(open(p))['version'])
    except: pass

if len(versions) == 1:
    print(f'  version consistent: {versions.pop()}')
    sys.exit(0)
else:
    print(f'  FAIL: inconsistent versions: {versions}')
    sys.exit(1)
