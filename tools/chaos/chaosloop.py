import os
import random
import sqlite3
import sys
import time

import appctl

C = appctl.C
LOG = os.path.join(C, "chaos_loop.log")
MIN_CYCLES = int(sys.argv[1]) if len(sys.argv) > 1 else 15
MAX_CYCLES = int(sys.argv[2]) if len(sys.argv) > 2 else 60


def log(m):
    with open(LOG, "a") as f:
        f.write(f"{time.strftime('%H:%M:%S')} {m}\n")


def snapshot():
    try:
        db = sqlite3.connect(f"file:{os.path.join(appctl.DATA, 'plex-offline.db')}?mode=ro", uri=True, timeout=5)
        rows = db.execute("select id,rating_key,state,bytes_done,bytes_total,priority,error from downloads order by priority").fetchall()
        db.close()
        return rows
    except Exception as e:
        return f"snapshot error {e}"


def parts():
    out = []
    for root, _, files in os.walk(appctl.MEDIA):
        for fn in files:
            if fn.endswith(".part"):
                p = os.path.join(root, fn)
                out.append((fn, os.path.getsize(p)))
    return out


cycle = 0
while True:
    rows = snapshot()
    all_done = isinstance(rows, list) and rows and all(r[2] == "completed" for r in rows) and len(rows) >= 5
    if cycle >= MAX_CYCLES or (cycle >= MIN_CYCLES and all_done):
        log(f"END after {cycle} cycles; all_done={all_done}")
        break
    up = random.uniform(5, 40)
    log(f"cycle {cycle}: running for {up:.1f}s")
    time.sleep(up)
    log(f"cycle {cycle}: KILL; db={snapshot()} parts={parts()}")
    appctl.kill()
    time.sleep(random.uniform(0.5, 3))
    pid = appctl.start()
    log(f"cycle {cycle}: restarted pid={pid}")
    cycle += 1
