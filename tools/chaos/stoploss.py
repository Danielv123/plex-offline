"""Per-stop loss analysis (needs fakepms SENT log lines).

usage: python stoploss.py pause|shutdown|kill [n=3] [run_s=15]
For each stop: bytes the server sent for the active item(s) before the stop that are not durable
afterwards (lost), and how much of the already-sent data the app requests again after restart.
"""
import json
import re
import sys
import time

import appctl
import durability as du


def sent_ranges(a, b):
    out = {}
    with open(du.PMSLOG, "rb") as f:
        f.seek(a)
        for line in f.read(b - a).decode("utf-8", "replace").splitlines():
            m = re.search(r" PART (\d+) SENT (\d+)-(\d+)", line)
            if m:
                out.setdefault(m.group(1), []).append([int(m.group(2)), int(m.group(3))])
    return {rk: du.merge(v) for rk, v in out.items()}


def minus(rs, sub):
    out = []
    for a, b in rs:
        cur = [[a, b]]
        for c, d in sub:
            nxt = []
            for x, y in cur:
                if d <= x or c >= y:
                    nxt.append([x, y])
                else:
                    if x < c:
                        nxt.append([x, c])
                    if d < y:
                        nxt.append([d, y])
            cur = nxt
        out += cur
    return out


def one(mode, run_s):
    act = du._active_from_db()
    off0 = du.logsize()
    time.sleep(run_s)
    if mode == "pause":
        for rk, i in act.items():
            appctl.api("POST", f"/api/downloads/{i}/pause")
        time.sleep(3)
    elif mode == "shutdown":
        appctl.stop_graceful()
        time.sleep(1)
    else:
        appctl.kill()
        time.sleep(1)
    d = du.durable()
    off1 = du.logsize()
    if mode == "pause":
        for rk, i in act.items():
            appctl.api("POST", f"/api/downloads/{i}/resume")
    else:
        appctl.start()
        appctl.wait_api()
    time.sleep(12)
    off2 = du.logsize()
    sent = sent_ranges(off0, off1)
    req = du.pms_requests_since(off1)
    res = {}
    for rk in act:
        s = sent.get(rk, [])
        lost = minus(s, d[rk]["ranges"]) if rk in d else s
        res[rk] = {"sent_in_window": sum(b - a for a, b in s),
                   "lost_bytes": sum(b - a for a, b in lost), "lost_ranges": lost[:6],
                   "rerequested_already_sent": du.overlap(s, req.get(rk, [])),
                   "rerequested_durable": du.overlap(d[rk]["ranges"], req.get(rk, [])) if rk in d else None,
                   "content_ok": d.get(rk, {}).get("ok")}
    return res


if __name__ == "__main__":
    mode = sys.argv[1]
    n = int(sys.argv[2]) if len(sys.argv) > 2 else 3
    run_s = float(sys.argv[3]) if len(sys.argv) > 3 else 15
    for k in range(n):
        r = one(mode, run_s)
        print(mode, k, json.dumps(r), flush=True)
        du.record(f"stoploss_{mode}", r)
