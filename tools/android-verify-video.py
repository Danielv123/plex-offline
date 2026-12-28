"""Check the final APK after R8 and resource shrinking, including native archives."""
import argparse
from hashlib import sha256
from io import BytesIO
from pathlib import Path
import struct
from zipfile import ZipFile


ROOT = Path(__file__).resolve().parent.parent
RUNTIME = ROOT / "android/gen/android/app/build/generated/videoRuntime/res/raw/ytdlp"
PAGE = 16 * 1024


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def check_elf(name, data):
    if not data.startswith(b"\x7fELF"):
        return 0  # Includes symlink targets and Python files inside the archives.
    require(data[4:6] == b"\x02\x01", f"Expected a 64-bit little endian ELF in {name}")
    header = struct.unpack_from("<16sHHIQQQIHHHHHH", data)
    offset, stride, count = header[5], header[9], header[10]
    loads = 0
    for i in range(count):
        kind, _, file_pos, addr, _, _, _, alignment = struct.unpack_from(
            "<IIQQQQQQ", data, offset + stride * i)
        if kind == 1:  # PT_LOAD
            loads += 1
            require(alignment >= PAGE and (file_pos - addr) % PAGE == 0,
                    f"{name} cannot load on 16 KiB pages")
    require(loads, f"No loadable segments in {name}")
    return 1


def verify(apk, runtime):
    with ZipFile(apk) as z:
        # Release builds shorten resource paths. Compare content with the
        # checksum-verified Gradle output, independent of the resource name.
        require(any(f.filename.startswith("res/") and f.file_size == len(runtime)
                    and z.read(f) == runtime for f in z.infolist()),
                f"{apk} is missing the pinned yt-dlp resource")
        code = [z.read(n) for n in z.namelist() if n.startswith("classes") and n.endswith(".dex")]
        for marker in (b"installApk", b"regularVersion", b"Unexpected app or signing certificate"):
            require(any(marker in dex for dex in code), f"{apk} is missing installer code {marker!r}")
        for marker in (b"Lapp/plexoffline/VideoWorker;", b"po-progress:", b"--ffmpeg-location",
                       b"Lapp/plexoffline/VideoHubActivity;", b"Lapp/plexoffline/VideoPlaybackActivity;",
                       b"Lapp/plexoffline/VideoEntryActivity;", b"begin_interval", b"refresh_shelf",
                       b"sync_youtube", b"enable_report", b"youtube_history", b"onVideoFeedsChanged",
                       b"Lapp/plexoffline/VideoSyncWorker;", b"nativeVideoHistory", b"nativeVideoThumbnail",
                       b"youtube.readonly", b"drive.appdata"):
            require(any(marker in dex for dex in code), f"{apk} is missing video code {marker!r}")
        libs = {n for n in z.namelist() if n.startswith("lib/") and n.endswith(".so")}
        abis = {name.split("/")[1] for name in libs}
        require(abis and abis <= {"arm64-v8a", "x86_64"}, f"Unexpected release ABIs in {apk}: {abis}")
        checked = 0
        for abi in abis:
            for lib in ("plex_offline_android_lib", "ffmpeg", "python", "qjs", "ffmpeg.zip", "python.zip"):
                require(f"lib/{abi}/lib{lib}.so" in libs, f"{apk} is missing {lib} for {abi}")
        for name in sorted(libs):
            data = z.read(name)
            if name.endswith("/libplex_offline_android_lib.so"):
                abi = name.split("/")[1]
                for marker in (b"api.github.com/repos/Danielv123/plex-offline/releases/latest",
                               b"SHA256SUMS", b"/api/update/install-regular", b"/api/update/cancel",
                               f"plex-offline-{abi}.apk".encode()):
                    require(marker in data, f"{name} is missing updater code {marker!r}")
                for marker in (b"Java_app_plexoffline_NativeBridge_nativeVideo\0",
                               b"Java_app_plexoffline_NativeBridge_nativeVideoHistory\0",
                               b"Java_app_plexoffline_NativeBridge_nativeVideoThumbnail\0",
                               b"yt_catalog", b"yt_watch_clock", b"www.youtube.com/iframe_api", b"onVideoFeedsChanged",
                               b"youtubei.googleapis.com/youtubei/v1", b"yt_inner_cards", b"yt_inner_progress",
                               b"FEwhat_to_watch", b"FEsubscriptions", b"FEhistory", b"videostatsWatchtimeUrl"):
                    require(marker in data, f"{name} is missing {marker!r}")
            if name.endswith(".zip.so"):
                with ZipFile(BytesIO(data)) as nested:
                    n = sum(check_elf(f"{name}/{f.filename}", nested.read(f)) for f in nested.infolist())
                    require(n, f"No ELF files inside {name}")
                    checked += n
            else:
                require(check_elf(name, data), f"Expected ELF in {name}")
                checked += 1
        print(f"{apk} OK, yt-dlp {sha256(runtime).hexdigest()}, {checked} aligned native binaries")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("apk", nargs="+", type=Path)
    parser.add_argument("--runtime", type=Path, default=RUNTIME)
    args = parser.parse_args()
    verified = args.runtime.read_bytes()
    for path in args.apk:
        verify(path, verified)
