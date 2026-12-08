"""Durability checks for interrupted transfers. Results are appended to srv/durability.json.

usage:
  python durability.py kills N [min_s=10] [max_s=30]
      N hard kills. After each kill (app dead, so the DB is consistent) the durable state is
      read: bytes_done + the ranges recorded in kv download.ranges.*. The script checks that
      these bytes really hold the right content in the .part and that the total durable bytes
      grew since the previous cycle. Bytes that the restarted app asks the server for again,
      although they were durable, are counted as "re-requested".
  python durability.py graceful pause|shutdown [settle_s=20]
      Pause/resume via the API (or graceful Ctrl+C shutdown + restart) of the active
      transfer(s); reports what was lost at the stop and what was re-requested afterwards.
  python durability.py switchconn [hold_s=20]
      Graceful pause, connections_per_file 4 -> 1, resume (segmented -> single stream with
      ranges beyond the prefix), then pause, 1 -> 4, resume.
  python durability.py resent
      Bytes served per item vs file size (re-sent fraction).
"""
import hashlib
import json
import os
import random
import re
import sqlite3
import sys
import time

import appctl
import gen

SID = gen.MACHINE_ID
OUT = os.path.join(appctl.SRV, "durability.json")
PMSLOG = os.path.join(appctl.SRV, "fakepms.log")


def record(key, value):
    r = json.load(open(OUT)) if os.path.exists(OUT) else {}
    r.setdefault(key, []).append(value)
    with open(OUT, "w") as f:
        json.dump(r, f, indent=1)


def log(m):
    print(f"{time.strftime('%H:%M:%S')} {m}", flush=True)


def state():
    return json.load(open(os.path.join(appctl.SRV, "state.json")))


def size_of(st, rk):
    return int(st.get("size", {}).get(rk, gen.ITEMS[rk]["size"]))


def merge(rs):
    out = []
    for a, b in sorted(rs):
        if a >= b:
            continue
        if out and a <= out[-1][1]:
            out[-1][1] = max(out[-1][1], b)
        else:
            out.append([a, b])
    return out


def overlap(rs1, rs2):
    n = 0
    for a, b in rs1:
        for c, d in rs2:
            n += max(0, min(b, d) - max(a, c))
    return n


def durable(verify=True):
    """rk -> dict(state, done, ranges=[[a,b)...] incl. prefix, bytes, ok)."""
    db = sqlite3.connect(f"file:{os.path.join(appctl.DATA, 'plex-offline.db')}?mode=ro", uri=True,
                         timeout=10)
    try:
        rows = db.execute("select rating_key,state,bytes_done,bytes_total,etag from downloads").fetchall()
        kv = dict(db.execute("select key,value from kv where key like 'download.%'").fetchall())
    finally:
        db.close()
    st = state()
    res = {}
    for rk, s, done, total, etag in rows:
        size = size_of(st, rk)
        if s == "completed":
            res[rk] = {"state": s, "done": size, "ranges": [[0, size]], "bytes": size, "ok": True}
            continue
        rec = kv.get(f"download.ranges.{SID}.{rk}")
        extra = json.loads(rec)["ranges"] if rec else []
        rs = merge([[0, done]] + [list(x) for x in extra])
        info = {"state": s, "done": done, "extra": extra, "ranges": rs,
                "bytes": sum(b - a for a, b in rs), "ok": None}
        path = kv.get(f"download.path.{SID}.{rk}")
        if verify and path:
            part = path + ".part"
            ver = st["version"][rk]
            bad = []
            if os.path.exists(part):
                with open(part, "rb") as f:
                    for a, b in rs:
                        f.seek(a)
                        got = f.read(b - a)
                        want = b"".join(gen.read_range(rk, ver, a, b - 1)) if b > a else b""
                        if got != want:
                            bad.append([a, b, len(got)])
            elif info["bytes"] > 0:
                bad.append("part missing")
            info["ok"] = not bad
            info["bad"] = bad
        res[rk] = info
    return res


def pms_requests_since(off):
    """rk -> merged requested ranges [a, b) from fake server log after byte offset `off`."""
    req = {}
    with open(PMSLOG, "rb") as f:
        f.seek(off)
        for line in f.read().decode("utf-8", "replace").splitlines():
            m = re.search(r" PART (\d+) v\d+ \d+ range=\S+ -> (\d+)-(\d+)", line)
            if m:
                req.setdefault(m.group(1), []).append([int(m.group(2)), int(m.group(3)) + 1])
    return {rk: merge(v) for rk, v in req.items()}


def logsize():
    return os.path.getsize(PMSLOG)


def served():
    return appctl.pms("/_ctl/served")["per_rk"]


def rerequested(before, req):
    """Bytes requested again that were durable in `before` (only for unfinished items)."""
    out = {}
    for rk, rs in req.items():
        b = before.get(rk)
        if b and b["state"] != "completed":
            out[rk] = overlap(b["ranges"], rs)
    return out


def total_bytes(d):
    return sum(v["bytes"] for v in d.values())


# ------------------------------------------------------------------ kills

def kills(n, lo=10.0, hi=30.0):
    prev = None
    fails = []
    for i in range(n):
        up = random.uniform(lo, hi)
        time.sleep(up)
        sv0 = served()
        appctl.kill()
        d = durable()
        tot = total_bytes(d)
        bad = {rk: v.get("bad") for rk, v in d.items() if v["ok"] is False}
        grew = None if prev is None else tot - prev
        active = {rk: (v["done"], len(v.get("extra", [])), v["bytes"]) for rk, v in d.items()
                  if v["state"] != "completed"}
        all_done = all(v["state"] == "completed" for v in d.values()) and len(d) > 0
        if bad:
            fails.append(f"cycle {i}: durable bytes with wrong content {bad}")
        if prev is not None and grew <= 0 and not all_done:
            fails.append(f"cycle {i}: no durable progress (total {tot})")
        off = logsize()
        time.sleep(random.uniform(0.5, 2))
        pid = appctl.start()
        # what the restarted app re-requests of durable data is measured at the next kill
        log(f"cycle {i}: up {up:.1f}s, durable total {tot} (+{grew}), unfinished "
            f"{{rk: (prefix, n_ranges, durable)}}={active} content_ok={not bad} pid={pid}")
        record("kills", {"cycle": i, "up": round(up, 1), "durable_total": tot, "grew": grew,
                         "unfinished": active, "bad": bad, "log_off": off,
                         "served_before_kill": sv0})
        prev = tot
        # Re-requests by the run that just started are measured against this snapshot.
        globals().setdefault("_snaps", []).append((d, off))
        if all_done:
            log("all downloads complete")
            break
    # re-requested durable bytes per cycle (requests made after each restart, until next kill)
    snaps = globals().get("_snaps", [])
    rereq = []
    for j, (d, off) in enumerate(snaps):
        end = snaps[j + 1][1] if j + 1 < len(snaps) else None
        req = pms_requests_since(off)
        if end is not None:
            # restrict to the window between this restart and the next kill
            with open(PMSLOG, "rb") as f:
                f.seek(off)
                chunk = f.read(end - off).decode("utf-8", "replace")
            req = {}
            for line in chunk.splitlines():
                m = re.search(r" PART (\d+) v\d+ \d+ range=\S+ -> (\d+)-(\d+)", line)
                if m:
                    req.setdefault(m.group(1), []).append([int(m.group(2)), int(m.group(3)) + 1])
            req = {rk: merge(v) for rk, v in req.items()}
        rereq.append(rerequested(d, req))
    log(f"re-requested durable bytes per restart: {rereq}")
    res = {"cycles": len(snaps), "fails": fails, "rerequested_per_restart": rereq,
           "pass": not fails and not any(sum(x.values()) for x in rereq)}
    log(json.dumps(res))
    record("kills_summary", res)


# ------------------------------------------------------------------ graceful

def _active_from_db():
    db = sqlite3.connect(f"file:{os.path.join(appctl.DATA, 'plex-offline.db')}?mode=ro", uri=True,
                         timeout=10)
    try:
        return dict(db.execute("select rating_key,id from downloads where state='downloading'").fetchall())
    finally:
        db.close()


def graceful(mode, settle=20.0):
    act = _active_from_db()
    if not act:
        log("nothing downloading")
        return
    sv0 = served()
    if mode == "pause":
        for rk, i in act.items():
            appctl.api("POST", f"/api/downloads/{i}/pause")
        time.sleep(3)
        d = durable()
    else:
        t = appctl.stop_graceful()
        log(f"graceful shutdown took {t}s")
        if t is None:
            record("graceful", {"mode": mode, "error": "app did not stop"})
            return
        d = durable()
    sv1 = served()
    off = logsize()
    # Data the server sent for these items in this attempt but that is not durable = lost.
    if mode == "pause":
        for rk, i in act.items():
            appctl.api("POST", f"/api/downloads/{i}/resume")
    else:
        appctl.start()
        appctl.wait_api()
    time.sleep(settle)
    req = pms_requests_since(off)
    rr = rerequested(d, req)
    res = {"mode": mode, "items": list(act),
           "durable_at_stop": {rk: (d[rk]["done"], d[rk].get("extra"), d[rk]["ok"]) for rk in act},
           "served_during_stop_window": {rk: sv1.get(rk, 0) - sv0.get(rk, 0) for rk in act},
           "first_requests_after": {rk: req.get(rk, [])[:6] for rk in act},
           "rerequested_durable_bytes": rr,
           "content_ok": all(d[rk]["ok"] is not False for rk in act)}
    res["pass"] = res["content_ok"] and sum(rr.values()) == 0
    log(json.dumps(res))
    record("graceful", res)


# ------------------------------------------------------------------ connections switch

def set_conns(n):
    s = appctl.api("GET", "/api/settings")
    s["download_connections_per_file"] = n
    appctl.api("PUT", "/api/settings", s)


def switchconn(hold=20.0):
    steps = []
    for n in (1, 4, 1, 4):
        act = _active_from_db()
        if not act:
            log("nothing downloading")
            break
        for rk, i in act.items():
            appctl.api("POST", f"/api/downloads/{i}/pause")
        time.sleep(3)
        d = durable()
        off = logsize()
        set_conns(n)
        for rk, i in act.items():
            appctl.api("POST", f"/api/downloads/{i}/resume")
        time.sleep(hold)
        req = pms_requests_since(off)
        step = {"to_connections": n, "items": list(act),
                "durable_before": {rk: (d[rk]["done"], d[rk].get("extra"), d[rk]["ok"]) for rk in act},
                "requests_after": {rk: req.get(rk, [])[:8] for rk in act},
                "rerequested_durable_bytes": rerequested(d, req)}
        log(json.dumps(step))
        steps.append(step)
    record("switchconn", steps)


def resent():
    st = state()
    sv = served()
    out = {}
    for rk, n in sorted(sv.items()):
        size = size_of(st, rk)
        out[rk] = {"served": n, "size": size, "resent_fraction": round((n - size) / size, 4)}
    log(json.dumps(out, indent=1))
    record("resent", out)


if __name__ == "__main__":
    c = sys.argv[1]
    a = sys.argv[2:]
    if c == "kills":
        kills(int(a[0]), *(float(x) for x in a[1:3]))
    elif c == "graceful":
        graceful(a[0], *(float(x) for x in a[1:2]))
    elif c == "switchconn":
        switchconn(*(float(x) for x in a[:1]))
    elif c == "resent":
        resent()
    elif c == "snap":
        print(json.dumps(durable(), indent=1))
    else:
        print(__doc__)
