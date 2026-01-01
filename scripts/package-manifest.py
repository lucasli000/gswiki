#!/usr/bin/env python3
"""Hash a package directory into MANIFEST.json (supply-chain record)."""
import argparse
import hashlib
import json
from pathlib import Path


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--rustc", required=True)
    parser.add_argument("--cargo-lock-sha256", required=True)
    parser.add_argument("--web-lock-sha256", required=True)
    parser.add_argument("--built-at", required=True)
    args = parser.parse_args()

    root = Path(args.dir).resolve()
    output = Path(args.output).resolve()
    files = []
    for path in sorted(root.rglob("*")):
        if not path.is_file() or path.resolve() == output:
            continue
        relative = path.relative_to(root).as_posix()
        files.append(
            {"path": relative, "bytes": path.stat().st_size, "sha256": sha256(path)}
        )
    manifest = {
        "format": 1,
        "name": "dsh-gswiki",
        "version": args.version,
        "commit": args.commit,
        "target": args.target,
        "rustc": args.rustc,
        "cargo_lock_sha256": args.cargo_lock_sha256,
        "web_package_lock_sha256": args.web_lock_sha256,
        "built_at": args.built_at,
        "files": files,
    }
    output.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n")
    print(f"manifest: {output} ({len(files)} files)")


if __name__ == "__main__":
    main()
