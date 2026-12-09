"""Stamp a CI build number into the app version.

    python tools/ci-version.py <build number>

Sets the patch part of the version in Cargo.toml, android/Cargo.toml and
android/tauri.conf.json to the build number (major.minor stay as committed) and prints the
result, e.g. 0.1.42. The desktop app and the Android app compare these versions when they
look for updates (src/app/update.rs); Tauri derives the Android versionCode from it
(major * 1000000 + minor * 1000 + patch), so the patch must stay below 1000: bump minor in
all three files before that.
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def main() -> None:
    build = int(sys.argv[1])
    if not 0 < build < 1000:
        sys.exit(f"build number {build} out of range 1..999 (bump the minor version)")
    conf_path = ROOT / "android" / "tauri.conf.json"
    conf = json.loads(conf_path.read_text(encoding="utf-8"))
    major, minor = conf["version"].split(".")[:2]
    version = f"{major}.{minor}.{build}"

    for toml in (ROOT / "Cargo.toml", ROOT / "android" / "Cargo.toml"):
        text = toml.read_text(encoding="utf-8")
        # The first `version = "..."` is the [package] version.
        new, n = re.subn(r'(?m)^version = "[^"]*"', f'version = "{version}"', text, count=1)
        if n != 1:
            sys.exit(f"no package version in {toml}")
        toml.write_text(new, encoding="utf-8", newline="")

    text = conf_path.read_text(encoding="utf-8")
    new, n = re.subn(r'"version": "[^"]*"', f'"version": "{version}"', text, count=1)
    if n != 1:
        sys.exit(f"no version in {conf_path}")
    conf_path.write_text(new, encoding="utf-8", newline="")
    print(version)


if __name__ == "__main__":
    main()
