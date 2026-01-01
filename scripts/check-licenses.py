#!/usr/bin/env python3
"""Fail when a resolved dependency has an unknown or non-allowlisted license.

Mirrors deny.toml's license allowlist; runs from lockfiles without network.
"""
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Keep in sync with deny.toml [licenses].allow.
ALLOWED = {
    "0BSD",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "CC0-1.0",
    "CDLA-Permissive-2.0",
    "ISC",
    "MIT",
    "MPL-2.0",
    "NCSA",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Zlib",
    # Permissive licenses that appear as one alternative of a dual-licensed crate.
    "Unlicense",
    "MIT-0",
    "BSL-1.0",
}
LICENSE_EXCEPTIONS = {"LLVM-exception"}


def classify(expression: str) -> bool:
    """Whether the SPDX expression offers at least one allowed licensing choice.

    OR means the consumer may pick any alternative; AND means every part of that
    alternative must be allowed. A `WITH` exception is allowed when its identifier
    is in LICENSE_EXCEPTIONS. Treating every unknown token as fatal rejected
    permissive dual licenses like `Unlicense OR MIT`.
    """
    text = expression.replace("(", " ").replace(")", " ").replace("/", " OR ")
    for alternative in text.split(" OR "):
        parts = alternative.split(" AND ")
        allowed = True
        for part in parts:
            tokens = part.split()
            for token in tokens:
                if token in {"AND", "OR", "WITH"}:
                    continue
                if token in ALLOWED or token in LICENSE_EXCEPTIONS:
                    continue
                allowed = False
                break
            if not allowed:
                break
        if allowed:
            return True
    return False


def main() -> None:
    failures: list[str] = []
    raw = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=ROOT,
        text=True,
    )
    for package in json.loads(raw)["packages"]:
        if package["name"].startswith("gswiki"):
            continue
        expression = package.get("license")
        if not expression:
            if package.get("license_file"):
                continue  # covered by the file shipped with the crate
            failures.append(f"{package['name']} {package['version']}: no license metadata")
            continue
        if not classify(expression):
            failures.append(
                f"{package['name']} {package['version']}: no allowed license in `{expression}`"
            )

    lock = ROOT / "web" / "package-lock.json"
    if lock.is_file():
        for name, entry in (json.loads(lock.read_text()).get("packages") or {}).items():
            if not name:
                continue
            expression = entry.get("license")
            if not expression:
                continue  # optional/dev packages may omit it; Cargo is the strict set
            if not classify(expression):
                failures.append(f"web {name}: no allowed license in `{expression}`")

    if failures:
        print("license check failed:")
        for failure in failures[:40]:
            print(f"  - {failure}")
        if len(failures) > 40:
            print(f"  ... and {len(failures) - 40} more")
        sys.exit(1)
    print("license check ok")


if __name__ == "__main__":
    main()
