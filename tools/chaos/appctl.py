"""Helpers to start/kill the app and talk to its API."""
import json
import os
import subprocess
import sys
import time
import urllib.request

C = os.path.dirname(os.path.abspath(__file__))
EXE = os.path.join(C, "bin", "plex-offline.exe")
DATA = os.path.join(C, "data")
MEDIA = os.path.join(C, "media")
PIDFILE = os.path.join(C, "app.pid")
PMS_PORT = 32555


def env():
    e = dict(os.environ)
    # Make plex.tv unreachable (offline account side); local fake PMS is plain http.
    e["HTTPS_PROXY"] = "http://127.0.0.1:9"
    e["https_proxy"] = "http://127.0.0.1:9"
    e["NO_PROXY"] = "127.0.0.1,localhost"
    e["no_proxy"] = "127.0.0.1,localhost"
    e.pop("HTTP_PROXY", None)
    e.pop("http_proxy", None)
    e.pop("ALL_PROXY", None)
    e["RUST_BACKTRACE"] = "1"
    return e


def start():
    out = open(os.path.join(C, "app_stdout.txt"), "ab")
    p = subprocess.Popen([EXE, "--headless", "--data-dir", DATA], cwd=os.path.join(C, "bin"),
                         stdout=out, stderr=subprocess.STDOUT, env=env(),
                         creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
    with open(PIDFILE, "w") as f:
        f.write(str(p.pid))
    return p.pid


def kill():
    if not os.path.exists(PIDFILE):
        return
    pid = open(PIDFILE).read().strip()
    if pid:
        subprocess.run(["taskkill", "/F", "/PID", pid], capture_output=True)
    os.remove(PIDFILE)
    time.sleep(0.5)


def base():
    for _ in range(60):
        p = os.path.join(DATA, "instance-url.txt")
        if os.path.exists(p):
            u = open(p).read().strip()
            if u:
                return u.rstrip("/")
        time.sleep(0.5)
    raise RuntimeError("no instance url")


def api(method, path, body=None, timeout=30):
    url = base() + path
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method,
                                 headers={"X-Requested-With": "plex-offline",
                                          "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read() or b"null")


def wait_api(timeout=60):
    t = time.time()
    while time.time() - t < timeout:
        try:
            return api("GET", "/api/status", timeout=5)
        except Exception:
            time.sleep(0.5)
    raise RuntimeError("api not up")


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "start":
        print(start())
    elif cmd == "kill":
        kill()
    elif cmd == "api":
        body = json.loads(sys.argv[4]) if len(sys.argv) > 4 else None
        print(json.dumps(api(sys.argv[2], sys.argv[3], body), indent=1))
