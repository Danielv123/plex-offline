"""Check the unsigned TizenForge package and optionally assemble an offline TV test kit."""
import argparse
from hashlib import sha256
from io import BytesIO
from pathlib import Path
import stat
import subprocess
import tempfile
from urllib.request import urlopen
import xml.etree.ElementTree as ET
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parent.parent
APP = "app.plexoffline.tv"
TPK = "plex-offline-tv-unsigned.tpk"
LIBRARY = "libplex_offline_tv.so"
VIDEO = "res/app/video/"
NOTICES = "res/licenses/video/"
PINNED = {
    VIDEO + "bin/python3": "38c34e776d907484823f42dc91de56043b962f1e0738366812b128b7f5390e16",
    VIDEO + "yt-dlp": "64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf",
    VIDEO + "roots.pem": "81ffe9877138a9e9bee56e067479a5abd59c65cdbb310d830b13108e1afe4e33",
    NOTICES + "yt-dlp.txt": "7e12e5df4bae12cb21581ba157ced20e1986a0508dd10d0e8a4ab9a4cf94e85c",
}
# Hash sorted sha256sum lines relative to each directory. This pins the entire
# Python distribution after removing pip, including the intentionally empty files.
TREES = {
    VIDEO + "lib/": "09a08d1275a08d75be25f682da1ebca021e5b4ae863fb46d8a94d729b3b4eeb3",
    NOTICES + "python/": "750157cfdf57f4c0484609d43d23cd08ea61df9c85c5d3a88238bc3cbc9f494d",
}
NAMESPACE = {"": "http://tizen.org/ns/packages"}
CLI_RELEASE = "https://github.com/TizenForge/tizenforge/releases/download/v0.2.3/"
CLI_FILES = {
    "tizenforge-x86_64-linux": "73daa2b624233297cd3491858ff2fc09e28a393b0b5a0e3977a90bf563714ac6",
    "tizenforge-x86_64-linux-licenses.tar.gz": "f7c11eb3c71b2b0ebd747b69165269e64ec9de64cdaa7f9ef88a2d7ad68141ba",
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check_arm(data, name):
    # ELF32, little endian, ET_DYN, EM_ARM and EF_ARM_ABI_FLOAT_SOFT.
    require(data[:6] == b"\x7fELF\x01\x01" and data[16:20] == b"\x03\x00\x28\x00"
            and int.from_bytes(data[36:40], "little") & 0x600 == 0x200,
            f"Expected a soft-float ARM shared object or PIE: {name}")


def verify_video(z, files):
    for name, digest in PINNED.items():
        require(sha256(z.read(name)).hexdigest() == digest, f"Wrong SHA-256 for {name}")
    for folder, expected in TREES.items():
        digest = sha256()
        for path in sorted(path for path in files if path.startswith(folder)):
            data = z.read(path)
            digest.update(f"{sha256(data).hexdigest()}  {path[len(folder):]}\n".encode())
            if data.startswith(b"\x7fELF"):
                check_arm(data, path)
        require(digest.hexdigest() == expected, f"Unexpected runtime files under {folder}")
    for binary in ("bin/python3", "bin/qjs", "bin/ffmpeg", "lib/libpython3.14.so.1.0"):
        check_arm(z.read(VIDEO + binary), binary)
    with ZipFile(BytesIO(z.read(VIDEO + "yt-dlp"))) as archive:
        for name in ("core", "lib"):
            require(archive.getinfo(f"yt_dlp_ejs/yt/solver/{name}.min.js").file_size,
                    "Missing bundled yt-dlp JavaScript component")
    for package, source in ((VIDEO + "resolve.py", "resolve.py"), (NOTICES + "SOURCES.txt", "NOTICE")):
        require(z.read(package).replace(b"\r\n", b"\n")
                == (ROOT / "tizen/runtime" / source).read_bytes().replace(b"\r\n", b"\n"),
                f"Stale package file: {package}")


def verify(tpk, version=None):
    with ZipFile(tpk) as z:
        expected = {
            "bin/TizenForge.Loader.dll", "bin/tfdotnet", "bin/libtfloader.so",
            "res/app/" + LIBRARY, "shared/res/tv.png", "tizen-manifest.xml",
            "res/licenses/LICENSE", "res/licenses/THIRD-PARTY.txt",
            "res/licenses/README.txt", "res/licenses/rust-std.html",
            "res/licenses/TizenForge-GPL-3.0.txt",
            VIDEO + "bin/qjs", VIDEO + "bin/ffmpeg", VIDEO + "resolve.py",
            NOTICES + "SOURCES.txt", NOTICES + "QuickJS.txt", NOTICES + "FFmpeg.txt",
            *PINNED,
        }
        require(len(z.namelist()) == len(set(z.namelist())), "Duplicate ZIP path")
        for entry in z.infolist():
            parts = entry.filename.removesuffix("/").split("/")
            require(not set(parts) & {"", ".", ".."} and "\\" not in entry.filename
                    and ":" not in entry.filename and not stat.S_ISLNK(entry.external_attr >> 16),
                    "Unsafe package path")
        files = [entry.filename for entry in z.infolist() if not entry.is_dir()]
        flat = {path for path in files if not path.startswith(tuple(TREES))}
        require(flat == expected, f"Unexpected unsigned package contents: {flat ^ expected}")
        require(z.testzip() is None, "Bad ZIP checksum")
        require(all(z.getinfo(path).file_size for path in flat), "Empty package file")
        verify_video(z, files)
        manifest = ET.fromstring(z.read("tizen-manifest.xml"))
        require(manifest.get("package") == APP, "Wrong package")
        if version is not None:
            require(manifest.get("version") == version, "TV package version differs from release")
        profile = manifest.find("profile", NAMESPACE)
        require(profile is not None and profile.get("name") == "tv-samsung", "Wrong profile")
        apps = manifest.findall("ui-application", NAMESPACE)
        require(len(apps) == 1 and apps[0].get("appid") == APP
                and apps[0].get("exec") == "TizenForge.Loader.dll", "Wrong entry point")
        meta = {m.get("key"): m.get("value") for m in apps[0].findall("metadata", NAMESPACE)}
        require(meta.get("tizenforge.loader.library") == LIBRARY, "Wrong Rust library")
        require(meta.get("http://samsung.com/tv/metadata/use.network") == "false",
                "TV must be able to open the app offline")
        wanted = {"internet", "externalstorage", "network.get", "appmanager.launch"}
        permissions = {p.text for p in manifest.findall("privileges/privilege", NAMESPACE)}
        require(permissions == {"http://tizen.org/privilege/" + p for p in wanted},
                "Review changed privileges")
        lib = z.read("res/app/" + LIBRARY)
        check_arm(lib, LIBRARY)
        check_arm(z.read("bin/libtfloader.so"), "libtfloader.so")
        require(b"tizenforge_app_main\x00" in lib, "Missing TizenForge entry point")
        require(b"libsqlite3.so" not in lib, "TV needs bundled SQLite")
        for marker in (b"plex-offline-samsung-s95c.zip", b"App updates", b"Save update kit to USB",
                       b"api.github.com/repos/Danielv123/plex-offline/releases/latest", b"SHA256SUMS"):
            require(marker in lib, f"Missing TV updater: {marker!r}")
        for marker in (b"yt_catalog", b"yt_watch_clock", b"yt_thumbnails",
                       b"youtubei.googleapis.com/youtubei/v1", b"yt_inner_cards", b"yt_inner_progress",
                       b"FEwhat_to_watch", b"FEsubscriptions", b"FEhistory", b"videostatsWatchtimeUrl",
                       b"watch-history.json", b"subscriptions.csv",
                       b"www.youtube.com/iframe_api", b"drive.appdata"):
            require(marker in lib, f"Missing YouTube feature in TV library: {marker!r}")
    print(f"Verified {APP} {manifest.get('version')}    {sha256(tpk.read_bytes()).hexdigest()}")


def linux_tools(folder):
    files = {}
    for name, expected in CLI_FILES.items():
        with urlopen(CLI_RELEASE + name, timeout=60) as response:
            data = response.read(10 * 1024 * 1024)
        require(sha256(data).hexdigest() == expected, f"Wrong SHA-256 for {name}")
        path = folder / name
        path.write_bytes(data)
        files["linux-x86_64/" + ("tizenforge" if name.endswith("-linux") else name)] = path
    return files


def add_to_kit(archive, name, data):
    # Stable timestamps, even when rebuilding the kit on a different machine.
    info = ZipInfo(name)
    info.create_system = 3
    executable = name in {"linux-x86_64/tizenforge", "install-tv.sh"}
    info.external_attr = (0o100755 if executable else 0o100644) << 16
    archive.writestr(info, data, compress_type=ZIP_DEFLATED)


def kit(tpk, ffmpeg, with_linux_cli):
    source = ROOT / "android/gen/android/app/src/androidTest/assets"
    archive = tpk.parent / "plex-offline-samsung-s95c.zip"
    with tempfile.TemporaryDirectory(dir=tpk.parent) as temp:
        clip = Path(temp) / "Offline test pattern [tv_test_001].mp4"
        subprocess.run([
            ffmpeg, "-v", "error", "-nostdin", "-i", source / "pattern.mp4",
            "-i", source / "silence.m4a", "-map", "0:v:0", "-map", "1:a:0",
            "-c", "copy", "-movflags", "+faststart", clip,
        ], check=True)
        subprocess.run([
            ffmpeg, "-v", "error", "-xerror", "-nostdin", "-i", clip,
            "-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-",
        ], check=True)
        bundle = Path(temp) / archive.name
        files = {TPK: tpk, "README.md": ROOT / "tizen/README.md",
                 "install-tv.sh": ROOT / "tools/install-tv.sh", "Plex Videos/" + clip.name: clip}
        if with_linux_cli:
            files.update(linux_tools(Path(temp)))
        with ZipFile(bundle, "w") as z:
            hashes = []
            for name, path in files.items():
                data = path.read_bytes()
                add_to_kit(z, name, data)
                hashes.append(f"{sha256(data).hexdigest()}  {name}\n")
            add_to_kit(z, "SHA256SUMS", "".join(hashes))
        with ZipFile(bundle) as z:
            require(z.testzip() is None, "Bad kit checksum")
            for line in z.read("SHA256SUMS").decode().splitlines():
                expected, name = line.split("  ", 1)
                require(sha256(z.read(name)).hexdigest() == expected, f"Bad kit file: {name}")
        bundle.replace(archive)
    print(archive)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tpk", nargs="?", type=Path, default=ROOT / "dist" / TPK)
    parser.add_argument("--version", help="require this exact Tizen manifest version")
    parser.add_argument("--kit", action="store_true", help="include guide and USB test clip")
    parser.add_argument("--with-linux-cli", action="store_true",
                        help="download and include the pinned x86-64 TizenForge CLI and licenses")
    parser.add_argument("--ffmpeg", default="ffmpeg", help="FFmpeg executable for --kit")
    args = parser.parse_args()
    if args.with_linux_cli and not args.kit:
        parser.error("--with-linux-cli requires --kit")
    verify(args.tpk, args.version)
    if args.kit:
        kit(args.tpk, args.ffmpeg, args.with_linux_cli)
