"""Android helpers for the chaos harness: drive the release app on an emulator over adb.

usage: python android.py <serial> <cmd> [args]

The release build is not debuggable, so its database is written as root (`adb root`, works on
userdebug emulator images such as sdk_gphone*, not on Play Store images). Commands:

  shot <png>                   screenshot (binary-safe)
  ui                           dump the UI hierarchy, print clickable/text nodes
  tap <text>                   tap the first node whose text/content-desc contains <text>
  port                         the app's web UI port (from logcat or the shared_prefs-free DB)
  fwd <hostport>               adb forward tcp:<hostport> to the app's port
  api <hostport> METHOD PATH [json]   call the app API through a forward
  inject <pms_port> [settings-json]   stop the app, write a dummy sign-in + the fake server
                               (http://10.0.2.2:<pms_port>) + test settings into its DB
  block-tls on|off             reject the app's outgoing TCP 443 (makes plex.tv unreachable, like
                               the desktop harness' dead proxy; the fake server is plain http)
  files                        list media files with sizes (and .part leftovers)
  sha <rk,..> <statedir>       sha256 on the device vs the generator (current version/size)
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen  # noqa: E402

PKG = "app.plexoffline"
DATA = f"/data/data/{PKG}"
DB = f"{DATA}/plex-offline.db"
MEDIA = f"/storage/emulated/0/Android/data/{PKG}/files/media"
SERVER_ID = gen.MACHINE_ID


def adb_path():
    for root in (os.environ.get("ANDROID_HOME"), os.environ.get("ANDROID_SDK_ROOT"),
                 os.path.join(os.environ.get("LOCALAPPDATA", ""), "Android", "Sdk")):
        if root:
            p = os.path.join(root, "platform-tools", "adb.exe" if os.name == "nt" else "adb")
            if os.path.exists(p):
                return p
    return "adb"


ADB = adb_path()


def adb(serial, *args, check=False, timeout=120, binary=False):
    r = subprocess.run([ADB, "-s", serial, *args], capture_output=True, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError(f"adb {args}: {r.stderr.decode(errors='replace')}")
    return r.stdout if binary else r.stdout.decode(errors="replace")


def sh(serial, cmd, **kw):
    return adb(serial, "shell", cmd, **kw)


def shot(serial, path, scale=0.5):
    png = adb(serial, "exec-out", "screencap", "-p", binary=True)
    try:  # optional: smaller screenshots
        import io
        from PIL import Image
        im = Image.open(io.BytesIO(png))
        im.thumbnail((int(im.width * scale), int(im.height * scale)))
        im.save(path)
    except ImportError:
        with open(path, "wb") as f:
            f.write(png)


def ui_nodes(serial):
    sh(serial, "uiautomator dump /sdcard/ui.xml >/dev/null 2>&1")
    xml = sh(serial, "cat /sdcard/ui.xml")
    nodes = []
    for m in re.finditer(r"<node ([^>]*?)/?>", xml):
        a = dict(re.findall(r'([\w-]+)="([^"]*)"', m.group(1)))
        b = [int(x) for x in re.findall(r"\d+", a.get("bounds", ""))]
        if len(b) == 4:
            a["center"] = ((b[0] + b[2]) // 2, (b[1] + b[3]) // 2)
        nodes.append(a)
    return nodes


def tap_text(serial, text, exact=False):
    for n in ui_nodes(serial):
        for k in ("text", "content-desc", "resource-id"):
            v = n.get(k, "")
            if (v == text) if exact else (text.lower() in v.lower()):
                x, y = n["center"]
                sh(serial, f"input tap {x} {y}")
                return n
    return None


def app_port(serial):
    out = sh(serial, "logcat -d -s PlexOffline")
    ports = re.findall(r"web UI on http://127\.0\.0\.1:(\d+)/", out)
    if ports:
        return int(ports[-1])
    s = sh(serial, f"sqlite3 {DB} \"select value from kv where key='settings'\"").strip()
    if s:
        p = json.loads(s).get("web_port")
        if p:
            return int(p)
    raise RuntimeError("app port unknown")


def forward(serial, hostport, port=None):
    port = port or app_port(serial)
    adb(serial, "forward", f"tcp:{hostport}", f"tcp:{port}", check=True)
    return port


_REMOTE = {}


def remote_port(hostport):
    """The app port behind a host forward (the app rejects a Host header with another port)."""
    if hostport not in _REMOTE:
        out = subprocess.run([ADB, "forward", "--list"], capture_output=True, text=True).stdout
        for line in out.splitlines():
            m = re.match(r"\S+ tcp:(\d+) tcp:(\d+)", line)
            if m:
                _REMOTE[int(m.group(1))] = int(m.group(2))
    return _REMOTE.get(hostport, hostport)


def api(hostport, method, path, body=None, timeout=30):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{hostport}{path}", data=data, method=method,
                                 headers={"X-Requested-With": "plex-offline",
                                          "Host": f"127.0.0.1:{remote_port(hostport)}",
                                          "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read() or b"null")


def sql(serial, q):
    return sh(serial, f"sqlite3 {DB} \"{q}\"")


def inject(serial, pms_port, extra=None):
    """Like setupdb.py, for the app on the device (needs adb root)."""
    sh(serial, f"am force-stop {PKG}")
    time.sleep(1)
    conns = json.dumps([{"uri": f"http://10.0.2.2:{pms_port}", "local": True, "relay": False}])
    cur = sql(serial, "select value from kv where key='settings'").strip()
    s = json.loads(cur) if cur else {}
    s.update({"sync_interval_secs": 30, "min_free_space_mb": 200, "max_concurrent_downloads": 2,
              "download_connections_per_file": 4, "subtitle_languages": ["en"],
              "auto_subtitles": True, "yield_to_browsing": True, "bandwidth_limit_kbps": 0})
    s.update(extra or {})
    q = lambda v: v.replace("'", "''")  # noqa: E731
    script = "\n".join([
        "INSERT INTO kv(key,value) VALUES('account_token','dummy-chaos-token') "
        "ON CONFLICT(key) DO UPDATE SET value=excluded.value;",
        "INSERT OR REPLACE INTO servers(id,name,access_token,owned,connections_json,best_uri,last_seen) "
        f"VALUES('{SERVER_ID}','FakePMS','dummy-server-token',1,'{q(conns)}',NULL,NULL);",
        f"INSERT INTO kv(key,value) VALUES('settings','{q(json.dumps(s))}') "
        "ON CONFLICT(key) DO UPDATE SET value=excluded.value;",
    ])
    tmp = "/data/local/tmp/inject.sql"
    p = subprocess.run([ADB, "-s", serial, "shell", f"cat > {tmp}"], input=script.encode(),
                       capture_output=True)
    if p.returncode:
        raise RuntimeError(p.stderr)
    out = sh(serial, f"sqlite3 {DB} < {tmp}; rm {tmp}; "
                     f"sqlite3 {DB} \"select id,name,connections_json from servers\"")
    return out


def app_uid(serial):
    m = re.search(rf"package:{re.escape(PKG)} uid:(\d+)", sh(serial, f"pm list packages -U {PKG}"))
    return int(m.group(1))


def block_tls(serial, on):
    uid = app_uid(serial)
    rule = f"OUTPUT -m owner --uid-owner {uid} -p tcp --dport 443 -j REJECT"
    for ipt in ("iptables", "ip6tables"):
        while sh(serial, f"{ipt} -D {rule} 2>/dev/null && echo x").strip() == "x":
            pass
        if on:
            sh(serial, f"{ipt} -I {rule}")


def files(serial):
    out = sh(serial, f"find {MEDIA} -type f -exec stat -c '%s %n' {{}} + 2>/dev/null")
    return [(int(a), b) for a, b in (l.split(" ", 1) for l in out.splitlines() if " " in l)]


def episode_path(rk):
    it = gen.ITEMS[rk]
    if it["kind"] == "episode":
        return (f"{MEDIA}/TV Shows/{gen.SHOW_TITLE}/Season 01/"
                f"{gen.SHOW_TITLE} - S01E{it['index']:02d} - {it['title']}.mkv")
    return f"{MEDIA}/Movies/{gen.MOVIE_TITLE} ({gen.MOVIE_YEAR})/{gen.MOVIE_TITLE} ({gen.MOVIE_YEAR}).mkv"


def sha_check(serial, rks, statedir):
    state = json.load(open(os.path.join(statedir, "state.json")))
    res = {}
    for rk in rks:
        p = episode_path(rk)
        got = sh(serial, f"sha256sum '{p}' 2>/dev/null").split(" ")[0].strip()
        ver = state["version"][rk]
        size = int(state.get("size", {}).get(rk, gen.ITEMS[rk]["size"]))
        want = gen.sha256_of(rk, ver, size)
        srt = sh(serial, f"cat '{p[:-4]}.en.srt' 2>/dev/null")
        # adb shell may turn \n into \r\n: compare without CRs
        srt_ok = gen.srt_for(rk).decode().replace("\r", "").strip() in srt.replace("\r", "")
        res[rk] = {"sha_ok": got == want, "version": ver, "srt_ok": srt_ok, "got": got[:12]}
    return res


if __name__ == "__main__":
    serial, cmd, rest = sys.argv[1], sys.argv[2], sys.argv[3:]
    if cmd == "shot":
        shot(serial, rest[0])
    elif cmd == "ui":
        for n in ui_nodes(serial):
            t = n.get("text") or n.get("content-desc")
            if t or n.get("clickable") == "true":
                print(n.get("center"), n.get("class", "").split(".")[-1], repr(t), n.get("resource-id", ""))
    elif cmd == "tap":
        print(tap_text(serial, " ".join(rest)))
    elif cmd == "port":
        print(app_port(serial))
    elif cmd == "fwd":
        print(forward(serial, int(rest[0])))
    elif cmd == "api":
        body = json.loads(rest[3]) if len(rest) > 3 else None
        print(json.dumps(api(int(rest[0]), rest[1], rest[2], body), indent=1))
    elif cmd == "inject":
        print(inject(serial, int(rest[0]), json.loads(rest[1]) if len(rest) > 1 else None))
    elif cmd == "block-tls":
        block_tls(serial, rest[0] == "on")
    elif cmd == "files":
        for size, name in files(serial):
            print(size, name)
    elif cmd == "sha":
        print(json.dumps(sha_check(serial, rest[0].split(","), rest[1]), indent=1))
    else:
        sys.exit(__doc__)
