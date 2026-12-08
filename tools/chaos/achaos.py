"""Chaos loop for the Android app on emulators (see android.py; needs `adb root`).

usage: python achaos.py <statedir> <serial>:<pms_port>:<host_port> [...] [--cycles N] [--seed S]
       [--only action,action]

One thread per device. The fake server of each device (fakepms.py <pms_port> <statedir>/pms<port>)
is started here if it is not running, and must be the device's only server (android.py inject).
Each cycle runs the downloads for a while, then one action:

  kill9          kill -9 of the app process, relaunch after a few seconds
  kill9_nolaunch kill -9, app not reopened: time until the fake server sees bytes again
  amkill         HOME, then `am kill` (only kills a cached process), relaunch
  forcestop      am force-stop + relaunch
  screenoff      HOME + screen off for 60 s (served throughput in the background)
  wifi           Wi-Fi off for 45 s (cellular stays up, metered): no bytes may be served, status
                 says "Waiting for Wi-Fi"; Wi-Fi back on
  airplane       airplane mode for 30 s
  doze           unplugged, screen off, deviceidle force-idle for 60 s
  saver          battery saver for 60 s
  reboot         adb reboot, app NOT reopened: time from boot to the first served bytes
  lowspace       fill /data (via /data/media/0/Download/fill.bin, fallocate) below the app's
                 min_free_space_mb for 60 s, then remove it

Events: after cycle --offline-watch-at, the fake server is stopped, an item is marked watched in the
app, the app is killed and relaunched, and the server is started again (scrobble must arrive exactly
once); after cycle --remote-watch-at, an item is marked watched on the fake server (remote adoption).
Log: <statedir>/achaos-<serial>.log, results: <statedir>/achaos-<serial>.json.
"""
import argparse
import json
import os
import random
import re
import subprocess
import sys
import threading
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import android as A  # noqa: E402

C = os.path.dirname(os.path.abspath(__file__))
ALL = ["kill9_nolaunch", "forcestop", "screenoff", "wifi", "amkill", "airplane", "kill9", "doze",
       "saver", "reboot", "lowspace", "kill9", "forcestop", "wifi", "screenoff", "amkill"]

ap = argparse.ArgumentParser()
ap.add_argument("statedir")
ap.add_argument("devices", nargs="+")
ap.add_argument("--cycles", type=int, default=len(ALL))
ap.add_argument("--seed", type=int, default=1)
ap.add_argument("--only", default="")
ap.add_argument("--offline-watch", default="1002")
ap.add_argument("--offline-watch-at", type=int, default=4)
ap.add_argument("--remote-watch", default="1003")
ap.add_argument("--remote-watch-at", type=int, default=7)
ap.add_argument("--settle", type=int, default=1200, help="max seconds to wait for the queue at the end")
args = ap.parse_args()
os.makedirs(args.statedir, exist_ok=True)


class Dev:
    def __init__(self, spec):
        s, p, h = spec.split(":")
        self.serial, self.pms_port, self.host_port = s, int(p), int(h)
        self.sdir = os.path.join(args.statedir, f"pms{self.pms_port}")
        self.logf = os.path.join(args.statedir, f"achaos-{s}.log")
        self.res = {"cycles": [], "events": [], "resume_s": {}, "regressions": []}
        self.rng = random.Random(f"{args.seed}:{s}")

    # ---- fake server ----
    def served(self):
        u = f"http://127.0.0.1:{self.pms_port}/_ctl/served"
        return json.load(urllib.request.urlopen(u, timeout=10))["total"]

    def pms_running(self):
        try:
            self.served()
            return True
        except Exception:
            return False

    def pms_start(self):
        os.makedirs(self.sdir, exist_ok=True)
        out = open(os.path.join(self.sdir, "stdout.txt"), "ab")
        flags = getattr(subprocess, "DETACHED_PROCESS", 0) | getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        p = subprocess.Popen([sys.executable, os.path.join(C, "fakepms.py"), str(self.pms_port), self.sdir],
                             cwd=C, stdout=out, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                             creationflags=flags)
        with open(os.path.join(self.sdir, "pms.pid"), "w") as f:
            f.write(str(p.pid))
        for _ in range(40):
            if self.pms_running():
                return
            time.sleep(0.25)
        raise RuntimeError("fake server did not start")

    def pms_stop(self):
        """Stop whatever listens on the port (the server may have been started elsewhere)."""
        if os.name == "nt":
            out = subprocess.run(["netstat", "-ano", "-p", "tcp"], capture_output=True, text=True).stdout
            for line in out.splitlines():
                m = re.search(rf"127\.0\.0\.1:{self.pms_port}\s+\S+\s+LISTENING\s+(\d+)", line)
                if m:
                    subprocess.run(["taskkill", "/F", "/PID", m.group(1)], capture_output=True)
        time.sleep(1)

    # ---- device ----
    def log(self, m):
        line = f"{time.strftime('%H:%M:%S')} {m}"
        print(f"[{self.serial}] {line}", flush=True)
        with open(self.logf, "a", encoding="utf-8") as f:
            f.write(line + "\n")

    def sh(self, cmd, **kw):
        return A.sh(self.serial, cmd, **kw)

    def api(self, method, path, body=None):
        return A.api(self.host_port, method, path, body)

    def pid(self):
        return self.sh(f"pidof {A.PKG}").strip()

    def launch(self):
        self.sh("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard")
        self.sh(f"am start -n {A.PKG}/.MainActivity")

    def snapshot(self):
        rows = A.sql(self.serial, "select rating_key,state,bytes_done,bytes_total from downloads order by priority")
        out = {}
        for line in rows.splitlines():
            p = line.split("|")
            if len(p) == 4:
                out[p[0]] = (p[1], int(p[2] or 0), int(p[3] or 0))
        return out

    def parts(self):
        return [(os.path.basename(n), s) for s, n in A.files(self.serial) if n.endswith(".part")]

    def busy(self):
        return any(v[0] != "completed" for v in self.snapshot().values())

    def wait_bytes(self, timeout, min_bytes=262144):
        """Seconds until the fake server sent min_bytes more, or None."""
        t0, b0 = time.time(), self.served()
        while time.time() - t0 < timeout:
            time.sleep(2)
            try:
                if self.served() - b0 >= min_bytes:
                    return round(time.time() - t0, 1)
            except Exception:
                pass
        return None

    def rate(self, secs):
        b0, t0 = self.served(), time.time()
        time.sleep(secs)
        return round((self.served() - b0) / (time.time() - t0) / 1e6, 3)

    def wait_boot(self):
        subprocess.run([A.ADB, "-s", self.serial, "wait-for-device"], timeout=600)
        t0 = time.time()
        while time.time() - t0 < 600:
            if self.sh("getprop sys.boot_completed").strip() == "1":
                return
            time.sleep(2)

    def reroot(self):
        subprocess.run([A.ADB, "-s", self.serial, "root"], capture_output=True, timeout=60)
        time.sleep(3)
        subprocess.run([A.ADB, "-s", self.serial, "wait-for-device"], timeout=120)
        A.block_tls(self.serial, True)
        A.forward(self.serial, self.host_port, 32480)

    def status_blocked(self):
        try:
            return self.api("GET", "/api/status")["downloads"].get("blocked")
        except Exception as e:
            return f"api error {e}"

    # ---- actions ----
    def act(self, name):
        r = {}
        if name in ("kill9", "kill9_nolaunch"):
            r["pid"] = self.pid()
            self.sh(f"kill -9 {r['pid']}")
            if name == "kill9":
                time.sleep(self.rng.uniform(1, 5))
                self.launch()
                r["resume_s"] = self.wait_bytes(180)
            else:
                r["resume_s"] = self.wait_bytes(1200)
                r["pid_after"] = self.pid()
        elif name == "amkill":
            self.sh("input keyevent HOME")
            time.sleep(3)
            before = self.pid()
            self.sh(f"am kill {A.PKG}")
            time.sleep(2)
            r["killed"] = self.pid() != before
            r["bg_rate_MBps"] = self.rate(15)
            self.launch()
            r["resume_s"] = self.wait_bytes(180)
        elif name == "forcestop":
            self.sh(f"am force-stop {A.PKG}")
            time.sleep(self.rng.uniform(1, 5))
            self.launch()
            r["resume_s"] = self.wait_bytes(180)
        elif name == "screenoff":
            self.sh("input keyevent HOME; input keyevent KEYCODE_SLEEP")
            time.sleep(3)
            r["bg_rate_MBps"] = self.rate(60)
            self.launch()
            r["fg_rate_MBps"] = self.rate(20)
        elif name == "wifi":
            self.sh("svc wifi disable")
            time.sleep(8)
            b0 = self.served()
            time.sleep(35)
            r["served_while_cellular"] = self.served() - b0
            r["blocked"] = self.status_blocked()
            self.sh("svc wifi enable")
            r["resume_s"] = self.wait_bytes(180)
        elif name == "airplane":
            self.sh("cmd connectivity airplane-mode enable")
            time.sleep(5)
            b0 = self.served()
            time.sleep(25)
            r["served_while_airplane"] = self.served() - b0
            r["blocked"] = self.status_blocked()
            self.sh("cmd connectivity airplane-mode disable")
            r["resume_s"] = self.wait_bytes(180)
        elif name == "doze":
            self.sh("input keyevent HOME; input keyevent KEYCODE_SLEEP; dumpsys battery unplug")
            time.sleep(2)
            r["force_idle"] = self.sh("dumpsys deviceidle force-idle deep").strip()
            r["rate_in_doze_MBps"] = self.rate(60)
            self.sh("dumpsys deviceidle unforce; dumpsys battery reset")
            self.launch()
            r["resume_s"] = self.wait_bytes(180)
        elif name == "saver":
            self.sh("dumpsys battery unplug; settings put global low_power 1")
            time.sleep(2)
            r["fg_rate_saver_MBps"] = self.rate(30)
            self.sh("input keyevent HOME; input keyevent KEYCODE_SLEEP")
            r["bg_rate_saver_MBps"] = self.rate(30)
            self.sh("settings put global low_power 0; dumpsys battery reset")
            self.launch()
            r["resume_s"] = self.wait_bytes(180)
        elif name == "reboot":
            subprocess.run([A.ADB, "-s", self.serial, "reboot"], capture_output=True, timeout=60)
            t0 = time.time()
            time.sleep(10)
            self.wait_boot()
            r["boot_s"] = round(time.time() - t0, 1)
            self.reroot()
            r["resume_after_boot_s"] = self.wait_bytes(1500)
            r["pid_after"] = self.pid()
            r["blocked"] = self.status_blocked()
        elif name == "lowspace":
            df = self.sh("df -k /data | tail -1").split()
            avail_kb = int(df[3])
            fill_kb = max(0, avail_kb - 120 * 1024)
            self.sh(f"fallocate -l {fill_kb}k /data/media/0/Download/fill.bin")
            time.sleep(15)
            b0 = self.served()
            time.sleep(45)
            r["served_while_low"] = self.served() - b0
            r["blocked"] = self.status_blocked()
            r["snapshot_low"] = self.snapshot()
            self.sh("rm -f /data/media/0/Download/fill.bin")
            r["resume_s"] = self.wait_bytes(400)
        return r

    def offline_watch(self, rk):
        self.log(f"EVENT offline watch {rk}: stopping fake server")
        self.pms_stop()
        out = self.api("POST", f"/api/items/{A.SERVER_ID}/{rk}/watched", {"watched": True})
        self.log(f"  marked watched: {out.get('watch')}")
        time.sleep(20)
        self.sh(f"kill -9 {self.pid()}")
        time.sleep(2)
        self.launch()
        time.sleep(20)
        dirty = A.sql(self.serial, f"select watched,dirty from watch_state where rating_key='{rk}'").strip()
        self.log(f"  after kill while server down: watch_state={dirty}")
        self.pms_start()
        self.res["events"].append({"offline_watch": rk, "watch_state_while_down": dirty})

    def remote_watch(self, rk):
        u = f"http://127.0.0.1:{self.pms_port}/_ctl/watch?rk={rk}&watched=1"
        urllib.request.urlopen(u, timeout=10).read()
        self.log(f"EVENT remote watch {rk}")
        self.res["events"].append({"remote_watch": rk, "at": time.time()})

    def run(self):
        if not self.pms_running():
            self.pms_start()
        A.forward(self.serial, self.host_port, 32480)
        acts = [a for a in ALL if not args.only or a in args.only.split(",")]
        for i in range(args.cycles):
            name = acts[i % len(acts)]
            up = self.rng.uniform(8, 30)
            time.sleep(up)
            before = self.snapshot()
            self.log(f"cycle {i} {name} (busy={self.busy()}) before={before} parts={self.parts()}")
            t = time.time()
            try:
                r = self.act(name)
            except Exception as e:
                r = {"error": repr(e)}
            r["secs"] = round(time.time() - t, 1)
            time.sleep(10)
            after = self.snapshot()
            for rk, (st, done, total) in before.items():
                if rk in after and after[rk][1] < done and after[rk][0] != "completed":
                    self.res["regressions"].append({"cycle": i, "rk": rk, "before": done, "after": after[rk][1]})
            self.log(f"cycle {i} {name} -> {json.dumps(r, default=str)} after={after}")
            self.res["cycles"].append({"i": i, "action": name, **r})
            if i == args.offline_watch_at:
                self.offline_watch(args.offline_watch)
            if i == args.remote_watch_at:
                self.remote_watch(args.remote_watch)
            self.save()
        t0 = time.time()
        while self.busy() and time.time() - t0 < args.settle:
            time.sleep(10)
        self.res["settle_s"] = round(time.time() - t0, 1)
        self.res["final"] = self.snapshot()
        self.log(f"END settle={self.res['settle_s']}s final={self.res['final']}")
        self.save()

    def save(self):
        with open(os.path.join(args.statedir, f"achaos-{self.serial}.json"), "w") as f:
            json.dump(self.res, f, indent=1, default=str)


devs = [Dev(s) for s in args.devices]
ths = [threading.Thread(target=d.run) for d in devs]
for t in ths:
    t.start()
for t in ths:
    t.join()
