import hashlib
import json
import os
import sqlite3
import sys

import appctl
import gen

C = appctl.C
state = json.load(open(os.path.join(C, "srv", "state.json")))
db = sqlite3.connect(f"file:{os.path.join(appctl.DATA, 'plex-offline.db')}?mode=ro", uri=True, timeout=5)
fails = []


def sha_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        while True:
            b = f.read(1 << 20)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


expected_rks = sys.argv[1].split(",") if len(sys.argv) > 1 else []
dl = {r[0]: r for r in db.execute(
    "select rating_key,state,bytes_done,bytes_total,completed_at,rule_id,priority,error,id from downloads")}
items = {r[0]: r for r in db.execute("select rating_key,title,local_path,part_size,local_thumb from items")}
print("downloads:")
for rk, r in sorted(dl.items(), key=lambda kv: kv[1][6]):
    print("  ", r)
for rk in expected_rks:
    d = dl.get(rk)
    if not d:
        fails.append(f"{rk}: no download row")
        continue
    if d[1] != "completed":
        fails.append(f"{rk}: state {d[1]} ({d[7]})")
        continue
    lp = items[rk][2]
    if not lp or not os.path.isfile(lp):
        fails.append(f"{rk}: local file missing {lp}")
        continue
    it = gen.ITEMS[rk]
    if it["kind"] == "episode":
        exp_name = f"Chaos Show - S01E{it['index']:02d} - {it['title']}.mkv"
        exp_dir = os.path.join(appctl.MEDIA, "TV Shows", "Chaos Show", "Season 01")
    else:
        exp_name = "Chaos Movie (2020).mkv"
        exp_dir = os.path.join(appctl.MEDIA, "Movies", "Chaos Movie (2020)")
    if os.path.normcase(lp) != os.path.normcase(os.path.join(exp_dir, exp_name)):
        fails.append(f"{rk}: unexpected path {lp}")
    ver = state["version"][rk]
    got = sha_file(lp)
    want = gen.sha256_of(rk, ver)
    ok = got == want
    print(f"  {rk} size={os.path.getsize(lp)} expected={it['size']} v{ver} sha_ok={ok}")
    if not ok:
        # Which earlier version matches, if any?
        others = [v for v in range(1, ver) if gen.sha256_of(rk, v) == got]
        fails.append(f"{rk}: SHA MISMATCH (matches older versions {others})")
    srt = os.path.join(os.path.dirname(lp), os.path.splitext(exp_name)[0] + ".en.srt")
    if not os.path.isfile(srt):
        fails.append(f"{rk}: sidecar srt missing ({srt})")
    elif gen.srt_for(rk).decode().replace("\r\n", "\n").strip() not in open(srt, encoding="utf-8-sig").read().replace("\r\n", "\n"):
        fails.append(f"{rk}: srt content differs")
leftovers = []
allfiles = []
for root, _, files in os.walk(appctl.MEDIA):
    for fn in files:
        allfiles.append(os.path.relpath(os.path.join(root, fn), appctl.MEDIA))
        if fn.endswith(".part") or fn.endswith(".tmp"):
            leftovers.append(os.path.join(root, fn))
print("media files:")
for f in sorted(allfiles):
    print("  ", f)
if leftovers:
    fails.append(f"leftover partial files: {leftovers}")
subs = db.execute("select rating_key,language,source,local_path from subtitles").fetchall()
print("subtitles rows:", len(subs))
for s in subs:
    print("  ", s)
print("completion order:", [r[0] for r in sorted([d for d in dl.values() if d[4]], key=lambda d: d[4])])
print("FAILS:" if fails else "ALL OK")
for f in fails:
    print("  -", f)
