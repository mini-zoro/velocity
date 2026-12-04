#!/usr/bin/env python3
"""Bump the winget and Scoop manifests to a published release.

usage: scripts/update-packaging.py <version> <SHA256SUMS>

The checksum file is the one attached to the GitHub release; this script never
downloads anything itself.
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def replace(path: Path, pattern: str, value: str) -> None:
    text = path.read_text(encoding="utf-8")
    updated, count = re.subn(pattern, value, text, count=1, flags=re.MULTILINE)
    if count != 1:
        sys.exit(f"{path.relative_to(ROOT)}: {pattern!r} not found")


def main() -> None:
    if len(sys.argv) != 3:
        sys.exit(__doc__.strip())
    version, sums_path = sys.argv[1], Path(sys.argv[2])
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        sys.exit(f"version must be x.y.z, got {version!r}")
    sums = {}
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        fields = line.split()
        if len(fields) == 2:
            sums[fields[1]] = fields[0]
    archive = f"Velocity-{version}-windows-x64.zip"
    setup = f"Velocity-{version}-windows-x64-setup.exe"
    missing = [name for name in (archive, setup) if name not in sums]
    if missing:
        sys.exit(f"SHA256SUMS is missing: {', '.join(missing)}")
    tag = f"v{version}"
    base = f"https://github.com/mini-zoro/velocity/releases/download/{tag}"

    winget = ROOT / "packaging/winget"
    for name in (
        "mini-zoro.Velocity.yaml",
        "mini-zoro.Velocity.installer.yaml",
        "mini-zoro.Velocity.locale.en-US.yaml",
    ):
        replace(winget / name, r"^PackageVersion: .*", f"PackageVersion: {version}")
    replace(
        winget / "mini-zoro.Velocity.installer.yaml",
        r"^    InstallerUrl: .*",
        f"    InstallerUrl: {base}/{setup}",
    )
    replace(
        winget / "mini-zoro.Velocity.installer.yaml",
        r"^    InstallerSha256: .*",
        f"    InstallerSha256: {sums[setup].upper()}",
    )
    replace(
        winget / "mini-zoro.Velocity.locale.en-US.yaml",
        r"^ReleaseNotesUrl: .*",
        f"ReleaseNotesUrl: {base.replace('/download/', '/tag/')}",
    )

    scoop_path = ROOT / "packaging/scoop/velocity.json"
    scoop = json.loads(scoop_path.read_text(encoding="utf-8"))
    scoop["version"] = version
    scoop["architecture"]["64bit"]["url"] = f"{base}/{archive}"
    scoop["architecture"]["64bit"]["hash"] = sums[archive]
    scoop_path.write_text(json.dumps(scoop, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"updated packaging manifests for {tag}")


if __name__ == "__main__":
    main()
