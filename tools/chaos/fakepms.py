"""Fake Plex Media Server with fault injection (stdlib only).

usage: python fakepms.py <port> <statedir> [--real <dir>]
--real <dir>: serve the playable test videos made by mkrealmedia.py (<dir>/manifest.json) for the
rating keys listed there (real bytes, durations, audio/subtitle streams and sidecar subtitles).
Control: GET /_ctl/state, /_ctl/faults?on=0|1, /_ctl/watch?rk=..&watched=1, /_ctl/flip?rk=..,
/_ctl/served (live served-bytes counters), /_ctl/shrink?rk=..&size=..&at_fraction=.. (arm an in-place
shrink: once that many bytes of rk were served, the same part key serves a new, smaller version).
"""
import json
import os
import random
import socket
import struct
import sys
import threading
import time
import zlib
from email.utils import formatdate
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit, parse_qs

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen  # noqa: E402

PORT = int(sys.argv[1])
SDIR = sys.argv[2]
# rk -> manifest entry (+ "path", "sidecar_ids") for real, playable media (see mkrealmedia.py).
REAL = {}
REAL_SUBS = {}  # sidecar stream id -> (path, content type)
if "--real" in sys.argv:
    _rdir = os.path.abspath(sys.argv[sys.argv.index("--real") + 1])
    with open(os.path.join(_rdir, "manifest.json")) as _f:
        REAL = json.load(_f)
    for _rk, _m in REAL.items():
        _m["path"] = os.path.join(_rdir, _m["file"])
        _m["size"] = os.path.getsize(_m["path"])
        for _k, _sc in enumerate(_m.get("sidecars", [])):
            _sid = 95000 + int(_rk) % 10000 * 10 + _k
            _sc["id"] = _sid
            REAL_SUBS[str(_sid)] = (os.path.join(_rdir, _sc["file"]), "text/plain; charset=utf-8")
STATE_FILE = os.path.join(SDIR, "state.json")
LOG_FILE = os.path.join(SDIR, "fakepms.log")
LOCK = threading.RLock()
LOGLOCK = threading.Lock()


def now_s():
    return int(time.time())


def default_state():
    st = {
        "watch": {rk: {"viewCount": 0, "viewOffset": 0, "lastViewedAt": None} for rk in gen.ITEMS},
        "version": {rk: 1 for rk in gen.ITEMS},
        "faults": {
            "on": True,
            "p503": 0.06, "pdrop": 0.15, "pstall_long": 0.03, "pstall_short": 0.07,
            "stall_long": [40, 75], "stall_short": [3, 15],
            "meta_p503": 0.04, "meta_pslow": 0.05,
            "rate_bps": 1_500_000,
        },
        "flip": {"rk": gen.ep_rk(4), "at_fraction": 0.4, "done": False},
        "served": {},
        "served_total": 0,
        "size": {},
        "shrink": {"rk": None, "at_fraction": 0.5, "size": 0, "done": False},
        "counts": {"scrobble": {}, "unscrobble": {}, "progress": {}, "timeline": {}},
    }
    # E01 already watched on the server (a day ago).
    st["watch"][gen.ep_rk(1)] = {"viewCount": 1, "viewOffset": 0, "lastViewedAt": now_s() - 86400}
    return st


if os.path.exists(STATE_FILE):
    with open(STATE_FILE) as f:
        STATE = json.load(f)
else:
    STATE = default_state()
for _k, _v in default_state().items():
    STATE.setdefault(_k, _v)


def size_of(rk):
    if rk in REAL:
        return REAL[rk]["size"]
    return int(STATE["size"].get(rk, gen.ITEMS[rk]["size"]))


def duration_of(rk):
    return REAL[rk]["duration_ms"] if rk in REAL else 1_500_000


def read_real(rk, a, b):
    with open(REAL[rk]["path"], "rb") as f:
        f.seek(a)
        left = b - a + 1
        while left > 0:
            piece = f.read(min(left, gen.BLOCK))
            if not piece:
                return
            left -= len(piece)
            yield piece


def save_state():
    tmp = STATE_FILE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(STATE, f, indent=1)
    os.replace(tmp, STATE_FILE)


with LOCK:
    save_state()


def log(msg):
    line = f"{time.strftime('%H:%M:%S')}.{int(time.time()*1000)%1000:03d} {msg}\n"
    with LOGLOCK:
        with open(LOG_FILE, "a") as f:
            f.write(line)


# --------------------------------------------------------------------- bandwidth
class Bucket:
    def __init__(self):
        self.lock = threading.Lock()
        self.tokens = 0.0
        self.last = time.monotonic()

    def take(self, n):
        rate = STATE["faults"].get("rate_bps", 0)
        if not rate:
            return
        while True:
            with self.lock:
                t = time.monotonic()
                self.tokens = min(rate, self.tokens + (t - self.last) * rate)
                self.last = t
                if self.tokens >= n:
                    self.tokens -= n
                    return
                need = (n - self.tokens) / rate
            time.sleep(min(need, 0.2))


BUCKET = Bucket()


# --------------------------------------------------------------------- metadata
def etag(rk):
    return f'"v{STATE["version"][rk]}-{rk}"'


def last_modified(rk):
    return formatdate(1700000000 + STATE["version"][rk] * 1000, usegmt=True)


def part_key(rk):
    it = gen.ITEMS[rk]
    return f"/library/parts/{it['part_id']}/1700000000/file.mkv"


def watch_fields(rk):
    w = STATE["watch"][rk]
    d = {}
    if w["viewCount"]:
        d["viewCount"] = w["viewCount"]
    if w["viewOffset"]:
        d["viewOffset"] = w["viewOffset"]
    if w["lastViewedAt"]:
        d["lastViewedAt"] = w["lastViewedAt"]
    return d


def media(rk, full):
    it = gen.ITEMS[rk]
    if rk in REAL:
        m = REAL[rk]
        part = {"id": it["part_id"], "key": part_key(rk), "size": size_of(rk), "container": m["container"],
                "file": f"/data/{m['file']}", "duration": m["duration_ms"]}
        if full:
            streams = []
            for k, st in enumerate(m["streams"]):
                streams.append(dict(st, id=it["sub_id"] * 10 + 1 + k))
            for sc in m.get("sidecars", []):
                streams.append({"id": sc["id"], "streamType": 3, "codec": sc["codec"],
                                "languageCode": sc["languageCode"], "forced": bool(sc.get("forced")),
                                "key": f"/library/streams/{sc['id']}", "displayTitle": sc["displayTitle"]})
            part["Stream"] = streams
        return [{"id": it["part_id"] + 100000, "container": m["container"], "duration": m["duration_ms"],
                 "Part": [part]}]
    part = {"id": it["part_id"], "key": part_key(rk), "size": size_of(rk), "container": "mkv",
            "file": f"/data/{rk}.mkv", "duration": 1_500_000}
    if full:
        part["Stream"] = [
            {"id": it["sub_id"] * 10 + 1, "streamType": 1, "codec": "h264"},
            {"id": it["sub_id"] * 10 + 2, "streamType": 2, "codec": "aac", "languageCode": "eng",
             "selected": True},
            {"id": it["sub_id"], "streamType": 3, "codec": "srt", "languageCode": "eng",
             "key": f"/library/streams/{it['sub_id']}", "displayTitle": "English (SRT External)"},
        ]
    return [{"id": it["part_id"] + 100000, "container": "mkv", "duration": 1_500_000, "Part": [part]}]


def item_meta(rk, full=False):
    if rk == gen.SHOW_RK:
        eps = [gen.ep_rk(n) for n in range(1, gen.N_EPISODES + 1)]
        viewed = sum(1 for e in eps if STATE["watch"][e]["viewCount"] > 0)
        return {"ratingKey": rk, "key": f"/library/metadata/{rk}/children", "type": "show",
                "title": gen.SHOW_TITLE, "year": 2021, "thumb": f"/library/metadata/{rk}/thumb/1",
                "leafCount": len(eps), "viewedLeafCount": viewed, "childCount": 1}
    if rk == gen.SEASON_RK:
        return {"ratingKey": rk, "type": "season", "title": "Season 1", "index": 1,
                "parentRatingKey": gen.SHOW_RK, "parentTitle": gen.SHOW_TITLE,
                "parentThumb": f"/library/metadata/{gen.SHOW_RK}/thumb/1", "leafCount": gen.N_EPISODES}
    it = gen.ITEMS.get(rk)
    if not it:
        return None
    base = {"ratingKey": rk, "key": f"/library/metadata/{rk}", "type": it["kind"], "title": it["title"],
            "duration": duration_of(rk), "summary": f"Summary of {it['title']}",
            "Media": media(rk, full), "Guid": [{"id": f"imdb://tt{rk}"}]}
    if it["kind"] == "episode":
        base.update({"grandparentTitle": gen.SHOW_TITLE, "grandparentRatingKey": gen.SHOW_RK,
                     "parentRatingKey": gen.SEASON_RK, "parentIndex": 1, "index": it["index"],
                     "parentTitle": "Season 1", "year": 2021,
                     "thumb": f"/library/metadata/{rk}/thumb/1",
                     "grandparentThumb": f"/library/metadata/{gen.SHOW_RK}/thumb/1"})
    else:
        base.update({"year": gen.MOVIE_YEAR, "thumb": f"/library/metadata/{rk}/thumb/1"})
    base.update(watch_fields(rk))
    return base


def container(metas, **extra):
    c = {"size": len(metas), "Metadata": metas}
    c.update(extra)
    return {"MediaContainer": c}


def episodes():
    return [item_meta(gen.ep_rk(n)) for n in range(1, gen.N_EPISODES + 1)]


PNG = None


def png_bytes():
    global PNG
    if PNG is None:
        w = h = 4
        raw = b"".join(b"\x00" + b"\xff\x00\x00" * w for _ in range(h))

        def chunk(t, d):
            c = struct.pack(">I", len(d)) + t + d
            return c + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
        PNG = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
               + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))
    return PNG


# --------------------------------------------------------------------- handler
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "FakePMS/1.0"

    def log_message(self, *a):
        pass

    def send_json(self, obj, status=200):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def send_bytes(self, data, ctype, status=200):
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def err(self, status, why=""):
        body = why.encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_PUT(self):
        self.do_GET()

    def do_GET(self):
        u = urlsplit(self.path)
        path = u.path
        q = {k: v[0] for k, v in parse_qs(u.query).items()}
        q.pop("X-Plex-Token", None)
        rng = self.headers.get("Range")
        f = STATE["faults"]
        try:
            if path.startswith("/_ctl/"):
                return self.ctl(path, q)
            if not self.headers.get("X-Plex-Token") and not path.startswith("/_ctl"):
                log(f"NOTOKEN {self.command} {path}")
            is_part = path.startswith("/library/parts/")
            if f["on"] and not is_part and path != "/identity":
                if random.random() < f["meta_p503"]:
                    log(f"FAULT 503 {self.command} {path}")
                    return self.err(503, "fault")
                if random.random() < f["meta_pslow"]:
                    time.sleep(random.uniform(2, 6))
            if is_part:
                return self.part(path, q, rng)
            log(f"{self.command} {path} {json.dumps(q) if q else ''}")
            return self.route(path, q)
        except (ConnectionError, OSError) as e:
            log(f"CONNERR {path}: {e}")
            self.close_connection = True

    def route(self, path, q):
        if path == "/identity":
            return self.send_json({"MediaContainer": {"size": 0, "machineIdentifier": gen.MACHINE_ID,
                                                      "claimed": True, "version": "1.43.0.0000"}})
        if path == "/library/sections":
            return self.send_json({"MediaContainer": {"size": 2, "Directory": [
                {"key": "1", "title": "TV Shows", "type": "show"},
                {"key": "2", "title": "Movies", "type": "movie"}]}})
        if path == "/library/sections/1/all":
            return self.send_json(container([item_meta(gen.SHOW_RK)], totalSize=1))
        if path == "/library/sections/2/all":
            return self.send_json(container([item_meta(gen.MOVIE_RK)], totalSize=1))
        if path == "/library/onDeck":
            with LOCK:
                nxt = [m for m in episodes() if not m.get("viewCount")]
            return self.send_json(container(nxt[:1]))
        if path == "/hubs/search":
            return self.send_json({"MediaContainer": {"size": 0, "Hub": []}})
        if path.startswith("/library/metadata/"):
            rest = path[len("/library/metadata/"):].split("/")
            keys = rest[0]
            sub = rest[1] if len(rest) > 1 else None
            if sub in ("thumb", "art"):
                return self.send_bytes(png_bytes(), "image/png")
            with LOCK:
                if sub == "allLeaves" and keys == gen.SHOW_RK:
                    return self.send_json(container(episodes()))
                if sub == "children" and keys == gen.SHOW_RK:
                    return self.send_json(container([item_meta(gen.SEASON_RK)]))
                if sub == "children" and keys == gen.SEASON_RK:
                    return self.send_json(container(episodes()))
                if sub == "subtitles":
                    return self.send_json({"MediaContainer": {"size": 0, "Stream": []}})
                if sub is None:
                    metas = [item_meta(k, full=True) for k in keys.split(",")]
                    if any(m is None for m in metas):
                        return self.err(404, "not found")
                    return self.send_json(container(metas))
            return self.err(404, "unknown metadata path")
        if path.startswith("/library/streams/"):
            sid = path.rsplit("/", 1)[1].split(".")[0]
            if sid in REAL_SUBS:
                p, ctype = REAL_SUBS[sid]
                with open(p, "rb") as f:
                    return self.send_bytes(f.read(), ctype)
            rk = gen.SUB_TO_RK.get(sid)
            if not rk:
                return self.err(404)
            return self.send_bytes(gen.srt_for(rk), "text/plain; charset=utf-8")
        if path.startswith("/photo/:/transcode"):
            return self.send_bytes(png_bytes(), "image/png")
        if path in ("/:/scrobble", "/:/unscrobble", "/:/progress", "/:/timeline"):
            return self.watch_call(path, q)
        return self.err(404, "unknown")

    def watch_call(self, path, q):
        rk = q.get("key") if path != "/:/timeline" else q.get("ratingKey")
        if rk and rk.startswith("/library/metadata/"):
            rk = rk.rsplit("/", 1)[1]
        kind = path[3:]
        with LOCK:
            if rk not in STATE["watch"]:
                log(f"WATCH {kind} unknown rk={rk}")
                return self.err(404)
            w = STATE["watch"][rk]
            if kind == "scrobble":
                w["viewCount"] += 1
                w["viewOffset"] = 0
                w["lastViewedAt"] = now_s()
            elif kind == "unscrobble":
                w["viewCount"] = 0
                w["viewOffset"] = 0
                w["lastViewedAt"] = None
            elif kind == "progress":
                w["viewOffset"] = int(q.get("time", "0"))
                w["lastViewedAt"] = now_s()
            elif kind == "timeline":
                w["viewOffset"] = int(q.get("time", "0"))
                w["lastViewedAt"] = now_s()
            c = STATE["counts"][kind]
            c[rk] = c.get(rk, 0) + 1
            save_state()
            log(f"WATCH {kind} rk={rk} q={json.dumps(q)} -> {json.dumps(w)}")
        self.send_bytes(b"", "text/plain")

    def ctl(self, path, q):
        with LOCK:
            if path == "/_ctl/faults":
                STATE["faults"]["on"] = q.get("on", "1") == "1"
                for k, v in q.items():
                    if k != "on" and k in STATE["faults"]:
                        STATE["faults"][k] = float(v)
            elif path == "/_ctl/watch":
                rk = q["rk"]
                if q.get("watched", "1") == "1":
                    w = STATE["watch"][rk]
                    w["viewCount"] += 1
                    w["viewOffset"] = 0
                    w["lastViewedAt"] = now_s()
                else:
                    STATE["watch"][rk] = {"viewCount": 0, "viewOffset": 0, "lastViewedAt": None}
            elif path == "/_ctl/served":
                return self.send_json({"total": STATE["served_total"], "per_rk": STATE["served"],
                                       "t": time.time()})
            elif path == "/_ctl/shrink":
                STATE["shrink"] = {"rk": q["rk"], "size": int(q["size"]),
                                   "at_fraction": float(q.get("at_fraction", "0.5")), "done": False}
            elif path == "/_ctl/noflip":
                STATE["flip"]["done"] = True
            elif path == "/_ctl/flip":
                rk = q["rk"]
                STATE["version"][rk] += 1
                log(f"CTL flip {rk} -> v{STATE['version'][rk]}")
            save_state()
            log(f"CTL {path} {json.dumps(q)}")
            return self.send_json(STATE)

    def part(self, path, q, rng):
        pid = path.split("/")[3]
        rk = gen.PART_TO_RK.get(pid)
        if not rk:
            return self.err(404, "no part")
        f = STATE["faults"]
        with LOCK:
            size = size_of(rk)
            sh = STATE["shrink"]
            served = STATE["served"].get(rk, 0)
            if not sh["done"] and sh["rk"] == rk and served >= size * sh["at_fraction"]:
                STATE["version"][rk] += 1
                STATE["size"][rk] = sh["size"]
                sh["done"] = True
                size = sh["size"]
                save_state()
                log(f"SHRINK {rk} after {served} bytes served -> v{STATE['version'][rk]} size {size} "
                    f"etag {etag(rk)}")
            fl = STATE["flip"]
            served = STATE["served"].get(rk, 0)
            if rk not in REAL and not fl["done"] and fl["rk"] == rk and served >= size * fl["at_fraction"]:
                STATE["version"][rk] += 1
                fl["done"] = True
                save_state()
                log(f"FLIP {rk} after {served} bytes served -> v{STATE['version'][rk]} etag {etag(rk)}")
            version = STATE["version"][rk]
            tag, lm = etag(rk), last_modified(rk)
        if f["on"] and random.random() < f["p503"]:
            log(f"PART {rk} range={rng} FAULT 503")
            return self.err(503, "busy")
        a, b = 0, size - 1
        status = 200
        if rng:
            try:
                spec = rng.split("=", 1)[1]
                s, e = spec.split("-", 1)
                a = int(s)
                b = int(e) if e else size - 1
                b = min(b, size - 1)
            except Exception:
                return self.err(400, "bad range")
            if a >= size:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{size}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            status = 206
        n = b - a + 1
        fault = None
        if f["on"]:
            r = random.random()
            if r < f["pdrop"]:
                fault = ("drop", random.randint(0, n - 1))
            elif r < f["pdrop"] + f["pstall_long"]:
                fault = ("stall", random.randint(0, n - 1), random.uniform(*f["stall_long"]))
            elif r < f["pdrop"] + f["pstall_long"] + f["pstall_short"]:
                fault = ("stall", random.randint(0, n - 1), random.uniform(*f["stall_short"]))
        log(f"PART {rk} v{version} {status} range={rng} -> {a}-{b} fault={fault}")
        self.send_response(status)
        self.send_header("Content-Type", "video/mp4" if REAL.get(rk, {}).get("container") == "mp4"
                         else "video/x-matroska")
        self.send_header("Content-Length", str(n))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("ETag", tag)
        self.send_header("Last-Modified", lm)
        if status == 206:
            self.send_header("Content-Range", f"bytes {a}-{b}/{size}")
        self.end_headers()
        sent = 0
        stalled = False
        pieces = read_real(rk, a, b) if rk in REAL else gen.read_range(rk, version, a, b)
        for piece in pieces:
            for off in range(0, len(piece), 16384):
                chunk = piece[off:off + 16384]
                if fault and fault[0] == "drop" and sent + len(chunk) > fault[1]:
                    cut = fault[1] - sent
                    if cut > 0:
                        self.wfile.write(chunk[:cut])
                        sent += cut
                        self._count(rk, cut)
                    log(f"PART {rk} DROP after {sent} bytes")
                    log(f"PART {rk} SENT {a}-{a + sent}")
                    self._abort()
                    return
                if fault and fault[0] == "stall" and not stalled and sent + len(chunk) > fault[1]:
                    stalled = True
                    log(f"PART {rk} STALL {fault[2]:.0f}s after {sent} bytes")
                    time.sleep(fault[2])
                BUCKET.take(len(chunk))
                try:
                    self.wfile.write(chunk)
                except OSError:
                    log(f"PART {rk} SENT {a}-{a + sent} (client closed)")
                    raise
                sent += len(chunk)
                self._count(rk, len(chunk))
        log(f"PART {rk} SENT {a}-{a + sent}")

    def _count(self, rk, n):
        with LOCK:
            STATE["served"][rk] = STATE["served"].get(rk, 0) + n
            STATE["served_total"] = STATE.get("served_total", 0) + n

    def _abort(self):
        self.close_connection = True
        try:
            self.wfile.flush()
            if random.random() < 0.5:
                # RST
                self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            else:
                self.connection.shutdown(socket.SHUT_RDWR)
            self.connection.close()
        except OSError:
            pass


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = False


if __name__ == "__main__":
    srv = Server(("127.0.0.1", PORT), H)
    log(f"START fakepms on {PORT} pid={os.getpid()} real={sorted(REAL)}")
    print(f"fakepms listening on {PORT}", flush=True)
    srv.serve_forever()
