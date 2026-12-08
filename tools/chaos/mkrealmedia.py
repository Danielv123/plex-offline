"""Generate small real (playable) test videos for the fake PMS (player tests).

usage: python mkrealmedia.py <ffmpeg.exe> [outdir] [seconds]

Writes <outdir>/manifest.json plus media and sidecar subtitle files. Start the fake server with
`python fakepms.py <port> <statedir> --real <outdir>` to serve these instead of random bytes for
the listed rating keys (episodes 6-8 and the movie), with matching durations and streams:

- E06: H.264 + AAC, audio eng + nor, embedded SRT (eng), sidecar ASS (nor) and SRT (eng)
- E07: HEVC + AAC, audio jpn + eng, embedded ASS (eng), sidecar SRT (eng) and forced SRT (eng)
- E08: H.264 + AC-3 (Dolby Digital) audio eng, sidecar SRT (eng)
- movie: H.264 + AAC eng, no subtitles
"""
import json
import os
import subprocess
import sys

import gen

FF = sys.argv[1]
OUT = sys.argv[2] if len(sys.argv) > 2 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "realmedia")
SECS = int(sys.argv[3]) if len(sys.argv) > 3 else 75
os.makedirs(OUT, exist_ok=True)


def ts(s):
    return f"{s // 3600:02d}:{s // 60 % 60:02d}:{s % 60:02d}"


def srt(path, label, every=5, forced=False):
    lines = []
    for i, t in enumerate(range(1, SECS - 1, every), 1):
        text = f"[{label}] forced sign at {t}s" if forced else f"[{label}] line {i} at {t}s"
        if forced and i % 3:
            continue
        lines.append(f"{i}\n{ts(t)},000 --> {ts(t + 3)},000\n{text}\n")
    with open(path, "w", encoding="utf-8") as f:
        f.write("\n".join(lines))


def ass(path, label, color="&H0000FFFF"):
    head = (
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n"
        "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, "
        "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, "
        "Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n"
        f"Style: Default,Arial,48,{color},&H000000FF,&H00000000,&H64000000,-1,0,0,0,100,100,0,0,1,3,1,2,40,40,40,1\n"
        f"Style: Top,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,-1,0,0,100,100,0,0,1,2,1,8,40,40,40,1\n\n"
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    )
    ev = []
    for i, t in enumerate(range(2, SECS - 1, 5), 1):
        ev.append(f"Dialogue: 0,{ts(t)[1:]}.00,{ts(t + 3)[1:]}.00,Default,,0,0,0,,[{label}] ASS styled {i} at {t}s")
        if i % 2 == 0:
            ev.append(f"Dialogue: 0,{ts(t)[1:]}.00,{ts(t + 3)[1:]}.00,Top,,0,0,0,,{{\\i1}}[{label}] top sign{{\\i0}}")
    with open(path, "w", encoding="utf-8") as f:
        f.write(head + "\n".join(ev) + "\n")


def run(args):
    print(" ".join(args[:3]), "...", args[-1])
    subprocess.run([FF, "-hide_banner", "-loglevel", "error", "-y"] + args, check=True)


def video_in(hue):
    return ["-f", "lavfi", "-i", f"testsrc2=size=1280x720:rate=25:duration={SECS},hue=h={hue}"]


def tone(freq):
    return ["-f", "lavfi", "-i", f"sine=frequency={freq}:sample_rate=48000:duration={SECS}"]


manifest = {}
e6, e7, e8 = gen.ep_rk(6), gen.ep_rk(7), gen.ep_rk(8)

# E06: H.264/AAC, two audio languages, embedded SRT, sidecars.
srt(os.path.join(OUT, "e06.embedded.eng.srt"), "E06 embedded EN")
srt(os.path.join(OUT, "e06.eng.srt"), "E06 sidecar EN")
ass(os.path.join(OUT, "e06.nor.ass"), "E06 NO")
run(video_in(0) + tone(440) + tone(660) + ["-i", os.path.join(OUT, "e06.embedded.eng.srt"),
    "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s",
    "-c:v", "libx264", "-preset", "veryfast", "-crf", "30", "-pix_fmt", "yuv420p",
    "-c:a", "aac", "-b:a", "96k", "-c:s", "srt",
    "-metadata:s:a:0", "language=eng", "-metadata:s:a:0", "title=English 440 Hz",
    "-metadata:s:a:1", "language=nor", "-metadata:s:a:1", "title=Norsk 660 Hz",
    "-metadata:s:s:0", "language=eng", "-metadata:s:s:0", "title=English (embedded)",
    os.path.join(OUT, "e06.mkv")])
manifest[e6] = {
    "file": "e06.mkv", "container": "mkv",
    "streams": [
        {"streamType": 1, "codec": "h264"},
        {"streamType": 2, "codec": "aac", "languageCode": "eng", "selected": True},
        {"streamType": 2, "codec": "aac", "languageCode": "nor"},
        {"streamType": 3, "codec": "srt", "languageCode": "eng", "displayTitle": "English (SRT)"},
    ],
    "sidecars": [
        {"file": "e06.nor.ass", "codec": "ass", "languageCode": "nor", "displayTitle": "Norsk (ASS External)"},
        {"file": "e06.eng.srt", "codec": "srt", "languageCode": "eng", "displayTitle": "English (SRT External)"},
    ],
}

# E07: HEVC/AAC, Japanese + English audio, embedded ASS, sidecar SRT + forced SRT.
ass(os.path.join(OUT, "e07.embedded.eng.ass"), "E07 embedded EN", color="&H0000FF00")
srt(os.path.join(OUT, "e07.eng.srt"), "E07 sidecar EN")
srt(os.path.join(OUT, "e07.eng.forced.srt"), "E07 EN", forced=True)
run(video_in(120) + tone(330) + tone(550) + ["-i", os.path.join(OUT, "e07.embedded.eng.ass"),
    "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s",
    "-c:v", "libx265", "-preset", "fast", "-crf", "32", "-pix_fmt", "yuv420p", "-tag:v", "hvc1",
    "-x265-params", "log-level=error",
    "-c:a", "aac", "-b:a", "96k", "-c:s", "ass",
    "-metadata:s:a:0", "language=jpn", "-metadata:s:a:0", "title=Japanese 330 Hz",
    "-metadata:s:a:1", "language=eng", "-metadata:s:a:1", "title=English 550 Hz",
    "-metadata:s:s:0", "language=eng", "-metadata:s:s:0", "title=English styled (embedded ASS)",
    os.path.join(OUT, "e07.mkv")])
manifest[e7] = {
    "file": "e07.mkv", "container": "mkv",
    "streams": [
        {"streamType": 1, "codec": "hevc"},
        {"streamType": 2, "codec": "aac", "languageCode": "jpn", "selected": True},
        {"streamType": 2, "codec": "aac", "languageCode": "eng"},
        {"streamType": 3, "codec": "ass", "languageCode": "eng", "displayTitle": "English (ASS)"},
    ],
    "sidecars": [
        {"file": "e07.eng.srt", "codec": "srt", "languageCode": "eng", "displayTitle": "English (SRT External)"},
        {"file": "e07.eng.forced.srt", "codec": "srt", "languageCode": "eng", "forced": True,
         "displayTitle": "English Forced (SRT External)"},
    ],
}

# E08: H.264 + AC-3 audio.
srt(os.path.join(OUT, "e08.eng.srt"), "E08 sidecar EN")
run(video_in(240) + tone(880) + ["-map", "0:v", "-map", "1:a",
    "-c:v", "libx264", "-preset", "veryfast", "-crf", "30", "-pix_fmt", "yuv420p",
    "-c:a", "ac3", "-b:a", "192k", "-metadata:s:a:0", "language=eng",
    os.path.join(OUT, "e08.mkv")])
manifest[e8] = {
    "file": "e08.mkv", "container": "mkv",
    "streams": [
        {"streamType": 1, "codec": "h264"},
        {"streamType": 2, "codec": "ac3", "languageCode": "eng", "selected": True},
    ],
    "sidecars": [
        {"file": "e08.eng.srt", "codec": "srt", "languageCode": "eng", "displayTitle": "English (SRT External)"},
    ],
}

# Movie: plain H.264/AAC mp4.
run(video_in(60) + tone(500) + ["-map", "0:v", "-map", "1:a",
    "-c:v", "libx264", "-preset", "veryfast", "-crf", "30", "-pix_fmt", "yuv420p",
    "-c:a", "aac", "-b:a", "96k", "-movflags", "+faststart", "-metadata:s:a:0", "language=eng",
    os.path.join(OUT, "movie.mp4")])
manifest[gen.MOVIE_RK] = {
    "file": "movie.mp4", "container": "mp4",
    "streams": [{"streamType": 1, "codec": "h264"},
                {"streamType": 2, "codec": "aac", "languageCode": "eng", "selected": True}],
    "sidecars": [],
}

for rk, m in manifest.items():
    m["size"] = os.path.getsize(os.path.join(OUT, m["file"]))
    m["duration_ms"] = SECS * 1000
with open(os.path.join(OUT, "manifest.json"), "w") as f:
    json.dump(manifest, f, indent=1)
print("wrote", os.path.join(OUT, "manifest.json"))
