"""Extra chaos scenarios. Results go to stdout and srv/scenarios.json (read by verify.py).

usage:
  python scenarios.py throughput [secs=60] [interval=0.3]
      Phase A (no UI activity), phase B (GET /api/servers/<id>/sections every `interval` s),
      phase A2 (no activity, half length). Throughput is taken from the fake server's live
      served-bytes counter. Faults are switched off for the measurement (rate cap stays).
      PASS when B >= 70% of A.
  python scenarios.py userfile-pre <rk>
      Write a user file at the exact path where rk would be saved (before it is enqueued).
  python scenarios.py userfile-mid <rk>
      Wait until rk is downloading, then write a user file at its final path.
  python scenarios.py lowspace [watch_secs=120]
      Set min_free_space_mb above the free space, watch notices (SSE) and the log for
      `watch_secs`, then restore the old value and wait for downloads to resume.
"""
import json
import os
import shutil
import sqlite3
import sys
import threading
import time
import urllib.request

import appctl
import gen

C = appctl.C
RESULTS = os.path.join(appctl.SRV, "scenarios.json")
SID = gen.MACHINE_ID


def load_results():
    if os.path.exists(RESULTS):
        return json.load(open(RESULTS))
    return {}


def save_result(key, value):
    r = load_results()
    r[key] = value
    with open(RESULTS, "w") as f:
        json.dump(r, f, indent=1)


def db_rows():
    db = sqlite3.connect(f"file:{os.path.join(appctl.DATA, 'plex-offline.db')}?mode=ro", uri=True,
                         timeout=5)
    try:
        return db.execute("select id,rating_key,state,bytes_done,bytes_total,error from downloads "
                          "order by priority").fetchall()
    finally:
        db.close()


def expected_path(rk):
    it = gen.ITEMS[rk]
    if it["kind"] == "episode":
        return os.path.join(appctl.MEDIA, "TV Shows", gen.SHOW_TITLE, "Season 01",
                            f"{gen.SHOW_TITLE} - S01E{it['index']:02d} - {it['title']}.mkv")
    return os.path.join(appctl.MEDIA, "Movies", f"{gen.MOVIE_TITLE} ({gen.MOVIE_YEAR})",
                        f"{gen.MOVIE_TITLE} ({gen.MOVIE_YEAR}).mkv")


def log_size():
    p = os.path.join(C, "app_stdout.txt")
    return os.path.getsize(p) if os.path.exists(p) else 0


def log_since(off):
    with open(os.path.join(C, "app_stdout.txt"), "rb") as f:
        f.seek(off)
        return f.read().decode("utf-8", "replace")


# ------------------------------------------------------------------ (a) throughput

def served():
    return appctl.pms("/_ctl/served")["total"]


def measure(secs, label):
    rows0 = db_rows()
    b0, t0 = served(), time.time()
    time.sleep(secs)
    b1, t1 = served(), time.time()
    rows1 = db_rows()
    bps = (b1 - b0) / (t1 - t0)
    active = sorted({r[1] for r in rows0 + rows1 if r[2] == "downloading"})
    print(f"  {label}: {b1 - b0} bytes in {t1 - t0:.1f}s = {bps / 1024:.0f} KiB/s; downloading={active}",
          flush=True)
    return {"bytes": b1 - b0, "secs": round(t1 - t0, 2), "bps": round(bps), "downloading": active}


def throughput(secs=60.0, interval=0.3):
    prev = appctl.pms("/_ctl/state")["faults"]
    appctl.pms("/_ctl/faults?on=0")
    try:
        time.sleep(5)  # let in-flight faulty requests drain
        a = measure(secs, "A  no UI activity")
        stop = threading.Event()
        stats = {"ok": 0, "err": 0, "lat": []}

        def hammer():
            while not stop.is_set():
                t = time.time()
                try:
                    appctl.api("GET", f"/api/servers/{SID}/sections", timeout=10)
                    stats["ok"] += 1
                    stats["lat"].append(time.time() - t)
                except Exception:
                    stats["err"] += 1
                stop.wait(max(0.0, interval - (time.time() - t)))

        th = threading.Thread(target=hammer, daemon=True)
        th.start()
        b = measure(secs, "B  UI activity every %.1fs" % interval)
        stop.set()
        th.join()
        a2 = measure(secs / 2, "A2 no UI activity")
    finally:
        appctl.pms("/_ctl/faults?on=%d" % (1 if prev["on"] else 0))
    lat = sorted(stats["lat"])
    ratio = b["bps"] / a["bps"] if a["bps"] else 0
    res = {"A": a, "B": b, "A2": a2, "ratio_B_over_A": round(ratio, 3),
           "requests_ok": stats["ok"], "requests_err": stats["err"],
           "latency_p50": round(lat[len(lat) // 2], 3) if lat else None,
           "latency_max": round(lat[-1], 3) if lat else None,
           "pass": ratio >= 0.7 and bool(a["downloading"]) and bool(b["downloading"])}
    print(json.dumps(res, indent=1))
    save_result("throughput", res)


# ------------------------------------------------------------------ (b) user files

def write_user_file(rk, how):
    p = expected_path(rk)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    data = (f"USER FILE for {rk} - not from Plex\n" * 4096).encode()
    with open(p, "xb") as f:
        f.write(data)
    import hashlib
    r = load_results().get("userfiles", {})
    r[rk] = {"path": p, "sha": hashlib.sha256(data).hexdigest(), "how": how,
             "at": time.strftime("%H:%M:%S")}
    save_result("userfiles", r)
    print(f"user file written: {p}")


def userfile_mid(rk, timeout=600):
    part = expected_path(rk) + ".part"
    t = time.time()
    while time.time() - t < timeout:
        if os.path.exists(part) and os.path.getsize(part) > 0:
            write_user_file(rk, f"mid-download (.part was {os.path.getsize(part)} bytes)")
            return
        time.sleep(0.5)
    print(f"timeout: {part} never appeared")
    sys.exit(1)


# ------------------------------------------------------------------ (d) low space

def sse_listener(events, stop):
    req = urllib.request.Request(appctl.base() + "/api/events",
                                 headers={"X-Requested-With": "plex-offline"})
    with urllib.request.urlopen(req, timeout=60) as r:
        while not stop.is_set():
            line = r.readline()
            if not line:
                break
            line = line.decode("utf-8", "replace").strip()
            if line.startswith("data:"):
                try:
                    ev = json.loads(line[5:].strip())
                except ValueError:
                    continue
                ev["_t"] = time.strftime("%H:%M:%S")
                events.append(ev)


def lowspace(watch_secs=120, wait_pause=900):
    s = appctl.api("GET", "/api/settings")
    old = s["min_free_space_mb"]
    free_mb = shutil.disk_usage(appctl.MEDIA).free // (1024 * 1024)
    high = free_mb + 1_000_000
    events = []
    stop = threading.Event()
    th = threading.Thread(target=sse_listener, args=(events, stop), daemon=True)
    th.start()
    time.sleep(1)
    rows_before = db_rows()
    off = log_size()
    s["min_free_space_mb"] = high
    appctl.api("PUT", "/api/settings", s)
    t_set = time.time()
    print(f"min_free_space_mb {old} -> {high} (free {free_mb} MB); waiting for the first pause, "
          f"then watching {watch_secs}s", flush=True)
    timeline = []
    t_pause = None
    while True:
        time.sleep(5)
        rows = db_rows()
        timeline.append((round(time.time() - t_set), [(r[1], r[2]) for r in rows]))
        if t_pause is None and any(r[2] == "paused" and (r[5] or "").startswith("Paused: ")
                                   for r in rows):
            t_pause = time.time()
            print(f"first low-space pause {t_pause - t_set:.0f}s after the change", flush=True)
        if t_pause is not None and time.time() - t_pause >= watch_secs:
            break
        if t_pause is None and time.time() - t_set > wait_pause:
            break
    t_window_end = time.time()
    log1 = log_since(off)
    notices1 = [e for e in events if e.get("type") == "notice" and e.get("level") == "warning"
                and "disk space" in (e.get("message") or "").lower()]
    states1 = [e for e in events if e.get("type") == "download_state"]
    rows_paused = db_rows()
    # restore
    off2 = log_size()
    s = appctl.api("GET", "/api/settings")
    s["min_free_space_mb"] = old
    appctl.api("PUT", "/api/settings", s)
    t_low = time.time()
    resumed_at = None
    while time.time() - t_low < 90:
        time.sleep(2)
        rows = db_rows()
        if not any(r[2] == "paused" and (r[5] or "").startswith("Paused: ")
                   for r in rows) and any(r[2] == "downloading" for r in rows):
            resumed_at = round(time.time() - t_low, 1)
            break
    time.sleep(10)
    rows_after = db_rows()
    log2 = log_since(off2)
    stop.set()

    def lines(text, *needles):
        return [ln for ln in text.splitlines() if any(n in ln for n in needles)]

    pause_lines = lines(log1, "Low disk space")
    resume_lines_during = lines(log1, "space available again")
    resume_lines_after = lines(log2, "space available again")
    # flapping: any download that went paused -> queued/downloading -> paused within the window
    flaps = {}
    for _, snap in timeline:
        for rk, st in snap:
            flaps.setdefault(rk, []).append(st)
    flapping = {rk: seq for rk, seq in flaps.items()
                if any(seq[i] == "paused" and seq[i + 1] != "paused" for i in range(len(seq) - 1))}
    paused_ids = [r[1] for r in rows_paused if r[2] == "paused"]
    res = {
        "old_mb": old, "high_mb": high,
        "pause_after_change_secs": round(t_pause - t_set) if t_pause else None,
        "paused_observed_secs": round(t_window_end - t_pause) if t_pause else 0,
        "notices_during_window": [(e["_t"], e.get("level"), e.get("message")) for e in notices1],
        "pause_log_lines": [ln[-200:] for ln in pause_lines],
        "resume_log_lines_during_window": resume_lines_during,
        "paused_at_end_of_window": paused_ids,
        "rows_before": rows_before, "rows_paused": rows_paused, "rows_after": rows_after,
        "flapping": flapping,
        "state_events_during_window": len(states1),
        "resumed_after_secs": resumed_at,
        "resume_log_lines_after": [ln[-160:] for ln in resume_lines_after],
        "all_notices": [(e["_t"], e.get("level"), e.get("message")) for e in events
                        if e.get("type") == "notice"],
    }
    res["pass_one_notice"] = len(notices1) == 1
    res["pass_no_flap"] = not flapping and not resume_lines_during and bool(paused_ids)
    res["pass_resume"] = resumed_at is not None and bool(resume_lines_after)
    print(json.dumps(res, indent=1, default=str))
    save_result("lowspace", res)


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "throughput":
        throughput(*(float(x) for x in sys.argv[2:4]))
    elif cmd == "userfile-pre":
        write_user_file(sys.argv[2], "pre-created before enqueue")
    elif cmd == "userfile-mid":
        userfile_mid(sys.argv[2])
    elif cmd == "lowspace":
        lowspace(float(sys.argv[2]) if len(sys.argv) > 2 else 120)
    else:
        print(__doc__)
