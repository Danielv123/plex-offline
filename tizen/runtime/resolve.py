"""Resolve one public video to time-limited media URLs for the native TV client."""
import json
import os
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT / "yt-dlp"))
os.environ["SSL_CERT_FILE"] = str(ROOT / "roots.pem")


def options(height, mode):
    if height not in (360, 720, 1080) or mode not in ("save", "stream"):
        raise ValueError("Invalid video request")
    # The native player needs seekable MP4. No live playlists or protected formats.
    video = f"[protocol=https][vcodec^=avc1][ext=mp4][height<={height}]"
    single = f"best{video}[acodec^=mp4a]"
    separate = f"bestvideo{video}+bestaudio[protocol=https][acodec^=mp4a][ext=m4a]"
    return {
        "format": f"{separate}/{single}" if mode == "save" and height > 360 else single,
        "js_runtimes": {"quickjs": {"path": str(ROOT / "bin" / "qjs")}},
        "remote_components": set(),
        "noplaylist": True, "cachedir": False, "quiet": True, "no_warnings": True,
        "socket_timeout": 12, "retries": 1, "extractor_retries": 1,
        "proxy": "", "ffmpeg_location": str(ROOT / "bin"), "skip_download": True,
    }


def resolve(video_id, height, mode):
    from yt_dlp import YoutubeDL

    if not re.fullmatch(r"[A-Za-z0-9_-]{11}", video_id):
        raise ValueError("Invalid video ID")
    with YoutubeDL(options(height, mode)) as client:
        info = client.extract_info("https://www.youtube.com/watch?v=" + video_id, download=False)
        if (info.get("id") != video_id or info.get("is_live") or info.get("has_drm")
                or info.get("availability") not in ("public", "unlisted", None)):
            raise ValueError("Not a public video")
        tracks = []
        for fmt in info.get("requested_formats") or [info]:
            if fmt.get("has_drm") or fmt.get("protocol") != "https":
                raise ValueError("Unsupported media")
            tracks.append({"url": fmt["url"], "format": fmt["format_id"],
                           "agent": fmt.get("http_headers", {}).get("User-Agent", ""),
                           "size": fmt.get("filesize"), "ext": fmt["ext"]})
        return {"id": video_id, "title": (info.get("title") or video_id)[:160],
                "duration": int(info.get("duration") or 0), "tracks": tracks}


def public_search(query):
    from yt_dlp import YoutubeDL

    if not 1 <= len(query.strip()) <= 150:
        raise ValueError("Invalid search")
    with YoutubeDL({"extract_flat": True, "skip_download": True, "quiet": True,
                    "no_warnings": True, "cachedir": False, "proxy": "",
                    "socket_timeout": 12, "extractor_retries": 1,
                    "playlistend": 12, "js_runtimes": {}, "remote_components": set()}) as client:
        results = client.extract_info("ytsearch12:" + query, download=False)
        return [{"id": v["id"], "title": (v.get("title") or v["id"])[:160],
                 "author": (v.get("channel") or v.get("uploader") or "")[:80],
                 "channel": (v.get("channel_id") or "")[:24],
                 "published": int(v.get("timestamp") or 0) * 1000}
                for v in results.get("entries") or []
                if v and re.fullmatch(r"[A-Za-z0-9_-]{11}", v.get("id", ""))]


def check():
    """Use local fixtures only. Exercise the same selectors as a real lookup."""
    import ssl
    from yt_dlp import YoutubeDL
    from yt_dlp.version import __version__
    from yt_dlp.utils._jsruntime import QuickJsRuntime

    formats = [
        {"format_id": "1", "ext": "mp4", "height": 360, "vcodec": "avc1", "acodec": "mp4a"},
        {"format_id": "2", "ext": "m4a", "vcodec": "none", "acodec": "mp4a"},
        {"format_id": "3", "ext": "mp4", "height": 720, "vcodec": "avc1", "acodec": "none"},
        {"format_id": "4", "ext": "mp4", "height": 1080, "vcodec": "avc1", "acodec": "none"},
        {"format_id": "5", "ext": "mp4", "height": 720, "vcodec": "av01", "acodec": "mp4a"},
    ]
    for fmt in formats:
        fmt.update(protocol="https", url="https://example.invalid/" + fmt["format_id"])
    with YoutubeDL(options(720, "stream")) as client:
        for height, mode, expected in ((720, "stream", "1"), (360, "save", "1"),
                                       (720, "save", "3+2"), (1080, "save", "4+2")):
            selector = client.build_format_selector(options(height, mode)["format"])
            chosen, = selector({"formats": formats, "incomplete_formats": False})
            if chosen["format_id"] != expected:
                raise ValueError("Unexpected video selection")
    return {"version": __version__, "roots": len(ssl.create_default_context().get_ca_certs()),
            "quickjs": bool(QuickJsRuntime(str(ROOT / "bin" / "qjs")).info)}


if __name__ == "__main__":
    try:
        if sys.argv[1:] == ["--check"]:
            print(json.dumps(check()))
        elif len(sys.argv) == 3 and sys.argv[1] == "--search":
            print(json.dumps(public_search(sys.argv[2])))
        else:
            print(json.dumps(resolve(sys.argv[1], int(sys.argv[2]), sys.argv[3])))
    except Exception as error:
        # Never expose URLs, request headers or exception details in TV logs.
        # Exit 2 lets the TV retry a transient lookup after a link drop.
        from yt_dlp.networking.exceptions import RequestError
        cause = getattr(error, "exc_info", None)
        if isinstance(error, (RequestError, TimeoutError, ConnectionError)) or (
                cause and isinstance(cause[1], (RequestError, TimeoutError, ConnectionError))):
            sys.exit(2)
        sys.exit(1)
