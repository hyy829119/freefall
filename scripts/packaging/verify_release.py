#!/usr/bin/env python3
"""Generate and verify SHA256 release checksums plus Scoop/WinGet manifests.

100% offline: operates only on local build artifacts and manifest templates.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path

CHUNK_BYTES = 1024 * 1024


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(CHUNK_BYTES):
            h.update(chunk)
    return h.hexdigest()


def write_checksums(files: list[Path], output: Path) -> dict[str, str]:
    digests: dict[str, str] = {}
    lines: list[str] = []
    for p in sorted(files, key=lambda x: x.name):
        digest = sha256_file(p)
        digests[p.name] = digest
        lines.append(f"{digest}  {p.name}")
    output.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return digests


def verify_checksums(checksums_file: Path, base_dir: Path) -> list[str]:
    errors: list[str] = []
    for lineno, raw in enumerate(checksums_file.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            errors.append(f"line {lineno}: malformed checksum entry")
            continue
        expected, name = parts[0].lower(), parts[1].strip().lstrip("*")
        if "/" in name or "\\" in name or ".." in name:
            errors.append(f"line {lineno}: unsafe filename '{name}'")
            continue
        target = base_dir / name
        if not target.is_file():
            errors.append(f"{name}: missing file")
            continue
        actual = sha256_file(target)
        if actual != expected:
            errors.append(f"{name}: sha256 mismatch (expected {expected}, got {actual})")
    return errors


def render_scoop_manifest(version: str, url: str, sha256: str) -> str:
    manifest = {
        "version": version,
        "description": "Freefall desktop voice & computer-use assistant for Windows",
        "homepage": "https://github.com/walidboulanouar/freefall",
        "license": "MIT",
        "architecture": {
            "64bit": {
                "url": url,
                "hash": sha256.lower(),
                "bin": ["freefall-windows.exe", "freefall-app.exe"],
                "shortcuts": [["freefall-app.exe", "Freefall"]],
            }
        },
        "checkver": "github",
        "autoupdate": {
            "architecture": {
                "64bit": {
                    "url": "https://github.com/walidboulanouar/freefall/releases/download/v$version/freefall-windows-x86_64.zip"
                }
            }
        },
    }
    return json.dumps(manifest, indent=2) + "\n"


def render_winget_manifest(version: str, url: str, sha256: str) -> str:
    return (
        f"PackageIdentifier: Freefall.Freefall\n"
        f"PackageVersion: {version}\n"
        f"PackageLocale: en-US\n"
        f"Publisher: Freefall Contributors\n"
        f"PackageName: Freefall\n"
        f"License: MIT\n"
        f"ShortDescription: Open-source desktop voice and computer-use assistant for Windows.\n"
        f"InstallerType: zip\n"
        f"NestedInstallerType: portable\n"
        f"NestedInstallerFiles:\n"
        f"  - RelativeFilePath: freefall-app.exe\n"
        f"    PortableCommandAlias: freefall-app\n"
        f"  - RelativeFilePath: freefall-windows.exe\n"
        f"    PortableCommandAlias: freefall-windows\n"
        f"Installers:\n"
        f"  - Architecture: x64\n"
        f"    InstallerUrl: {url}\n"
        f"    InstallerSha256: {sha256.upper()}\n"
        f"ManifestType: singleton\n"
        f"ManifestVersion: 1.6.0\n"
    )


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_gen = sub.add_parser("generate", help="Write SHA256SUMS.txt for release files")
    p_gen.add_argument("--out", type=Path, required=True)
    p_gen.add_argument("files", type=Path, nargs="+")

    p_ver = sub.add_parser("verify", help="Verify SHA256SUMS.txt against local files")
    p_ver.add_argument("--checksums", type=Path, required=True)
    p_ver.add_argument("--dir", type=Path, required=True)

    p_man = sub.add_parser("manifests", help="Render Scoop + WinGet manifests from a local zip")
    p_man.add_argument("--version", required=True)
    p_man.add_argument("--url", required=True)
    p_man.add_argument("--zip", type=Path, required=True)
    p_man.add_argument("--out-dir", type=Path, required=True)

    ns = ap.parse_args(argv)
    if ns.cmd == "generate":
        digests = write_checksums(ns.files, ns.out)
        print(f"Wrote {len(digests)} checksums to {ns.out}")
        return 0
    if ns.cmd == "verify":
        errs = verify_checksums(ns.checksums, ns.dir)
        if errs:
            for e in errs:
                print(f"ERROR: {e}")
            return 1
        print("SHA256 verification passed.")
        return 0
    digest = sha256_file(ns.zip)
    ns.out_dir.mkdir(parents=True, exist_ok=True)
    (ns.out_dir / "freefall.json").write_text(render_scoop_manifest(ns.version, ns.url, digest), encoding="utf-8")
    (ns.out_dir / "Freefall.yaml").write_text(render_winget_manifest(ns.version, ns.url, digest), encoding="utf-8")
    print(f"Rendered Scoop + WinGet manifests for v{ns.version} ({digest[:12]}...)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
