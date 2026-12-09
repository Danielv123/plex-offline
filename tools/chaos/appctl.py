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
SRV = os.path.join(C, "srv")
PIDFILE = os.path.join(C, "app.pid")
PMS_PIDFILE = os.path.join(SRV, "pms.pid")
PMS_PORT = 32555
PMS = f"http://127.0.0.1:{PMS_PORT}"
# The API needs the per-launch session cookie. Debug builds (only) take the secret from
# PLEX_OFFLINE_DEV_API_SECRET or from data\dev-api-secret.txt (see src/web/auth.rs).
DEV_SECRET = os.environ.get("PLEX_OFFLINE_DEV_API_SECRET") or "chaos-harness-dev-api-secret-0123456789"


def write_dev_secret():
    """Lets a debug build started by hand (README step 3) accept the harness too."""
    os.makedirs(DATA, exist_ok=True)
    with open(os.path.join(DATA, "dev-api-secret.txt"), "w") as f:
        f.write(DEV_SECRET)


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
    e["PLEX_OFFLINE_DEV_API_SECRET"] = DEV_SECRET
    return e


def start():
    write_dev_secret()
    out = open(os.path.join(C, "app_stdout.txt"), "ab")
    # Own (hidden) console: hard kills use taskkill; graceful stops send Ctrl+C to that console
    # only (see stop_graceful), which reaches nothing but the app.
    # The "ignore Ctrl+C" attribute is inherited; clear it so the app gets the event.
    import ctypes
    ctypes.windll.kernel32.SetConsoleCtrlHandler(None, False)
    si = subprocess.STARTUPINFO()
    si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
    si.wShowWindow = 0  # SW_HIDE
    p = subprocess.Popen([EXE, "--headless", "--data-dir", DATA], cwd=os.path.join(C, "bin"),
                         stdout=out, stderr=subprocess.STDOUT, env=env(), startupinfo=si,
                         creationflags=subprocess.CREATE_NEW_CONSOLE)
    with open(PIDFILE, "w") as f:
        f.write(str(p.pid))
    return p.pid


_CTRL_C_HELPER = r"""
import ctypes, sys
k = ctypes.windll.kernel32
pid = int(sys.argv[1])
k.FreeConsole()
if not k.AttachConsole(pid):
    sys.exit(2)
k.SetConsoleCtrlHandler(None, True)  # this helper ignores the event itself
ok = k.GenerateConsoleCtrlEvent(0, 0)  # CTRL_C_EVENT to every process on the app's console
sys.exit(0 if ok else 3)
"""


def stop_graceful(timeout=30):
    """Ctrl+C to the app (graceful shutdown). Returns seconds until it exited, or None."""
    if not os.path.exists(PIDFILE):
        return None
    pid = int(open(PIDFILE).read().strip())
    t = time.time()
    r = subprocess.run([sys.executable, "-c", _CTRL_C_HELPER, str(pid)], capture_output=True,
                       creationflags=subprocess.CREATE_NO_WINDOW)
    if r.returncode != 0:
        return None
    while time.time() - t < timeout:
        out = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True,
                             text=True).stdout
        if str(pid) not in out:
            os.remove(PIDFILE)
            return round(time.time() - t, 2)
        time.sleep(0.2)
    return None


def kill():
    if not os.path.exists(PIDFILE):
        return
    pid = open(PIDFILE).read().strip()
    if pid:
        subprocess.run(["taskkill", "/F", "/PID", pid], capture_output=True)
    os.remove(PIDFILE)
    time.sleep(0.5)


def pms_start(real=None):
    """Start the fake PMS; `real` = a mkrealmedia.py output dir to serve playable videos."""
    os.makedirs(SRV, exist_ok=True)
    out = open(os.path.join(SRV, "stdout.txt"), "ab")
    extra = ["--real", real] if real else []
    p = subprocess.Popen([sys.executable, os.path.join(C, "fakepms.py"), str(PMS_PORT), SRV] + extra,
                         cwd=C, stdout=out, stderr=subprocess.STDOUT,
                         creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
    with open(PMS_PIDFILE, "w") as f:
        f.write(str(p.pid))
    for _ in range(40):
        try:
            pms("/_ctl/served")
            break
        except Exception:
            time.sleep(0.25)
    return p.pid


def pms_kill():
    """Kill only the fake PMS this harness started (pidfile)."""
    if not os.path.exists(PMS_PIDFILE):
        return
    pid = open(PMS_PIDFILE).read().strip()
    if pid:
        subprocess.run(["taskkill", "/F", "/PID", pid], capture_output=True)
    os.remove(PMS_PIDFILE)
    time.sleep(0.5)


def pms(path, timeout=10):
    with urllib.request.urlopen(PMS + path, timeout=timeout) as r:
        return json.loads(r.read() or b"null")


def base():
    for _ in range(60):
        p = os.path.join(DATA, "instance-url.txt")
        if os.path.exists(p):
            u = open(p).read().strip()
            if u:
                return u.rstrip("/")
        time.sleep(0.5)
    raise RuntimeError("no instance url")


def headers(extra=None):
    """CSRF marker + session cookie (named after the port the app is bound to)."""
    port = base().rsplit(":", 1)[1]
    h = {"X-Requested-With": "plex-offline", "Cookie": f"po_s_{port}={DEV_SECRET}"}
    h.update(extra or {})
    return h


def api(method, path, body=None, timeout=30):
    url = base() + path
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method,
                                 headers=headers({"Content-Type": "application/json"}))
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
    elif cmd == "stop":
        print(stop_graceful())
    elif cmd == "pid":
        print(open(PIDFILE).read().strip() if os.path.exists(PIDFILE) else "")
    elif cmd == "pms-start":
        print(pms_start(sys.argv[3] if len(sys.argv) > 3 and sys.argv[2] == "--real" else None))
    elif cmd == "pms-kill":
        pms_kill()
    elif cmd == "pms":
        print(json.dumps(pms(sys.argv[2]), indent=1))
    elif cmd == "api":
        body = json.loads(sys.argv[4]) if len(sys.argv) > 4 else None
        print(json.dumps(api(sys.argv[2], sys.argv[3], body), indent=1))
