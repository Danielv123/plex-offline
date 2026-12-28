"""Stamp a CI build number into the app version.

    python tools/ci-version.py <build number>

Stamp the same version into every app and each workspace's local lock entries.
The TV cross build uses a locked copy of the shared core and its own manifest.
Tauri derives versionCode as major * 1000000 + minor * 1000 + patch.
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def main() -> None:
    build = int(sys.argv[1])
    if build < 1:
        sys.exit("build number must be positive")
    conf_path = ROOT / "android" / "tauri.conf.json"
    conf = json.loads(conf_path.read_text(encoding="utf-8"))
    major, minor, _ = map(int, conf["version"].split("."))
    # GitHub's run counter keeps increasing when the release line changes.
    minor += build // 1000
    if major > 255 or minor > 255:
        sys.exit("version exceeds Tizen's major/minor limit")
    version = f"{major}.{minor}.{build % 1000}"

    core = "plex_offline"
    for folder, packages in (("", [core]), ("android", [core, "plex-offline-android"]),
                             ("tizen", [core, "plex-offline-tv"])):
        toml = ROOT / folder / "Cargo.toml"
        text = toml.read_text(encoding="utf-8")
        # The first `version = "..."` is the [package] version.
        new, n = re.subn(r'(?m)^version = "[^"]*"', f'version = "{version}"', text, count=1)
        if n != 1:
            sys.exit(f"no package version in {toml}")
        toml.write_text(new, encoding="utf-8", newline="")

        lock = toml.with_name("Cargo.lock")
        text = lock.read_text(encoding="utf-8")
        for package in packages:
            pattern = rf'(?m)^(name = "{re.escape(package)}"\n)version = "[^"]*"'
            text, n = re.subn(pattern, rf'\g<1>version = "{version}"', text)
            if n != 1:
                sys.exit(f"expected one {package} entry in {lock}")
        lock.write_text(text, encoding="utf-8", newline="")

    text = conf_path.read_text(encoding="utf-8")
    new, n = re.subn(r'"version": "[^"]*"', f'"version": "{version}"', text, count=1)
    if n != 1:
        sys.exit(f"no version in {conf_path}")
    conf_path.write_text(new, encoding="utf-8", newline="")
    print(version)


if __name__ == "__main__":
    main()
