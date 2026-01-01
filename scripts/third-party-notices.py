#!/usr/bin/env python3
"""Generate THIRD_PARTY_NOTICES.md from the locked Cargo metadata and web lockfile.

No network: `cargo metadata --locked` reads the existing lockfile.
"""
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def cargo_packages():
    raw = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=ROOT,
        text=True,
    )
    data = json.loads(raw)
    packages = []
    for package in data["packages"]:
        if package["name"].startswith("gswiki"):
            continue
        license_text = package.get("license") or (
            f"see {package['license_file']}" if package.get("license_file") else "UNKNOWN"
        )
        packages.append((package["name"], package["version"], license_text))
    return sorted(set(packages))


def web_packages():
    lock = ROOT / "web" / "package-lock.json"
    if not lock.is_file():
        return []
    data = json.loads(lock.read_text())
    packages = []
    for name, entry in (data.get("packages") or {}).items():
        if not name:  # workspace root
            continue
        short = name.split("node_modules/")[-1]
        license_text = entry.get("license") or "UNKNOWN"
        version = entry.get("version") or ""
        packages.append((short, version, license_text))
    return sorted(set(packages))


def render(title, packages):
    lines = [f"## {title}", "", "| 包 | 版本 | 许可证 |", "|---|---|---|"]
    for name, version, license_text in packages:
        lines.append(f"| {name} | {version} | {license_text} |")
    lines.append("")
    return lines


def main():
    lines = [
        "# Third-Party Notices",
        "",
        "本文件由 `scripts/third-party-notices.py` 从 Cargo.lock 与 web/package-lock.json 生成；",
        "随发布包一起分发。若某个依赖显示 UNKNOWN，请在打包前补齐元数据，不要静默发布。",
        "",
        "GS Wiki 本体以 MIT 许可证发布，见 LICENSE。",
        "",
    ]
    lines += render("Rust dependencies (Cargo.lock)", cargo_packages())
    lines += render("Web dependencies (web/package-lock.json)", web_packages())
    unknown = [row for row in cargo_packages() + web_packages() if row[2] == "UNKNOWN"]
    if unknown:
        print(
            f"warning: {len(unknown)} dependencies have no license metadata: "
            + ", ".join(f"{name}@{version}" for name, version, _ in unknown),
            file=sys.stderr,
        )
    print("\n".join(lines))


if __name__ == "__main__":
    main()
