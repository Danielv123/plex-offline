"""Final verification.

usage: python verify.py --expect RK,RK [--deleted RK,RK] [--scrobble-once RK]

--expect         items that must be downloaded: completed, sha256 equal to the generator's content
                 for the server's current version and size, sidecar .en.srt present and correct
--deleted        items watched (remotely or offline) whose download must be cleaned up
--scrobble-once  item marked watched offline: the fake server must have seen exactly one scrobble
Also: user files written by scenarios.py are untouched and the item landed under another name,
no .part/.tmp leftovers, no unexpected media files, episodes requested in episode order.
"""
import argparse
import hashlib
import json
import os
import re
import sqlite3

import appctl
import gen

ap = argparse.ArgumentParser()
ap.add_argument("--expect", default="")
ap.add_argument("--deleted", default="")
ap.add_argument("--scrobble-once", default="")
args = ap.parse_args()
split = lambda s: [x for x in s.split(",") if x]  # noqa: E731

C = appctl.C
state = json.load(open(os.path.join(appctl.SRV, "state.json")))
scen = {}
if os.path.exists(os.path.join(appctl.SRV, "scenarios.json")):
    scen = json.load(open(os.path.join(appctl.SRV, "scenarios.json")))
userfiles = scen.get("userfiles", {})
db = sqlite3.connect(f"file:{os.path.join(appctl.DATA, 'plex-offline.db')}?mode=ro", uri=True, timeout=5)
fails = []
oks = []


def check(cond, ok_msg, fail_msg):
    (oks if cond else fails).append(ok_msg if cond else fail_msg)
    return cond


def sha_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        while True:
            b = f.read(1 << 20)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def base_path(rk):
    it = gen.ITEMS[rk]
    if it["kind"] == "episode":
        return os.path.join(appctl.MEDIA, "TV Shows", gen.SHOW_TITLE, "Season 01",
                            f"{gen.SHOW_TITLE} - S01E{it['index']:02d} - {it['title']}.mkv")
    return os.path.join(appctl.MEDIA, "Movies", f"{gen.MOVIE_TITLE} ({gen.MOVIE_YEAR})",
                        f"{gen.MOVIE_TITLE} ({gen.MOVIE_YEAR}).mkv")


def size_of(rk):
    return int(state.get("size", {}).get(rk, gen.ITEMS[rk]["size"]))


norm = lambda p: os.path.normcase(os.path.abspath(p))  # noqa: E731
dl = {r[0]: r for r in db.execute(
    "select rating_key,state,bytes_done,bytes_total,completed_at,rule_id,priority,error,id from downloads")}
items = {r[0]: r for r in db.execute("select rating_key,title,local_path,part_size from items")}
watch = {r[0]: r for r in db.execute("select rating_key,watched,view_count,dirty from watch_state")}
print("downloads:")
for rk, r in sorted(dl.items(), key=lambda kv: kv[1][6]):
    print("  ", r)

expected_files = set()
for rk in split(args.expect):
    d = dl.get(rk)
    if not check(d is not None and d[1] == "completed", f"{rk}: completed",
                 f"{rk}: download {'missing' if not d else d[1] + ' ' + str(d[7])}"):
        continue
    lp = items[rk][2]
    if not check(bool(lp) and os.path.isfile(lp), f"{rk}: file exists", f"{rk}: local file missing {lp}"):
        continue
    base = base_path(rk)
    if rk in userfiles:
        stem = os.path.splitext(os.path.basename(base))[0]
        alt = os.path.basename(lp)
        check(norm(lp) != norm(userfiles[rk]["path"])
              and norm(os.path.dirname(lp)) == norm(os.path.dirname(base))
              and alt.startswith(stem + " [") and alt.endswith(".mkv"),
              f"{rk}: landed under another name: {alt}",
              f"{rk}: unexpected path next to user file: {lp}")
    else:
        check(norm(lp) == norm(base), f"{rk}: path ok", f"{rk}: unexpected path {lp} (want {base})")
    ver = state["version"][rk]
    size = size_of(rk)
    got = sha_file(lp)
    want = gen.sha256_of(rk, ver, size)
    print(f"  {rk} size={os.path.getsize(lp)} server_size={size} v{ver} sha_ok={got == want}")
    if not check(got == want, f"{rk}: sha256 ok (v{ver}, {size} bytes)", f"{rk}: SHA MISMATCH"):
        others = [v for v in range(1, ver) if gen.sha256_of(rk, v) == got]
        fails.append(f"{rk}: content matches older full-size versions {others}")
    expected_files.add(norm(lp))
    srt = os.path.splitext(lp)[0] + ".en.srt"
    if check(os.path.isfile(srt), f"{rk}: sidecar srt present", f"{rk}: sidecar srt missing ({srt})"):
        expected_files.add(norm(srt))
        check(gen.srt_for(rk).decode().replace("\r\n", "\n").strip()
              in open(srt, encoding="utf-8-sig").read().replace("\r\n", "\n"),
              f"{rk}: srt content ok", f"{rk}: srt content differs")

for rk, uf in userfiles.items():
    p = uf["path"]
    if check(os.path.isfile(p), f"user file {rk} still exists", f"user file {rk} GONE: {p}"):
        check(sha_file(p) == uf["sha"], f"user file {rk} unchanged ({uf['how']})",
              f"user file {rk} OVERWRITTEN ({uf['how']})")
        expected_files.add(norm(p))

for rk in split(args.deleted):
    d = dl.get(rk)
    w = watch.get(rk)
    check(w is not None and w[1] == 1, f"{rk}: watched locally", f"{rk}: not watched locally ({w})")
    check(state["watch"][rk]["viewCount"] >= 1, f"{rk}: watched on server",
          f"{rk}: not watched on server {state['watch'][rk]}")
    lp = items.get(rk, (None, None, None))[2]
    check(d is None or d[1] != "completed", f"{rk}: download row cleaned up ({d and d[1]})",
          f"{rk}: download row still completed")
    check(not lp, f"{rk}: local_path cleared", f"{rk}: local_path still set {lp}")
    stem = os.path.splitext(os.path.basename(base_path(rk)))[0]
    left = []
    for fn in os.listdir(os.path.dirname(base_path(rk))) if os.path.isdir(os.path.dirname(base_path(rk))) else []:
        p = os.path.join(os.path.dirname(base_path(rk)), fn)
        if fn.startswith(stem) and norm(p) not in {norm(u["path"]) for u in userfiles.values()}:
            left.append(fn)
    check(not left, f"{rk}: files deleted", f"{rk}: files left behind {left}")

for rk in split(args.scrobble_once):
    n = state["counts"]["scrobble"].get(rk, 0)
    check(n == 1, f"{rk}: scrobbled exactly once", f"{rk}: scrobbled {n} times")
others = {k: v for k, v in state["counts"]["scrobble"].items() if k not in split(args.scrobble_once)}
check(not others, "no other scrobbles", f"unexpected scrobbles {others}")
check(not state["counts"]["unscrobble"], "no unscrobbles", f"unscrobbles {state['counts']['unscrobble']}")
nd = {rk: w for rk, w in watch.items() if w[3]}
check(not nd, "no dirty watch states left", f"dirty watch states {nd}")

leftovers, unexpected, allfiles = [], [], []
for root, _, files in os.walk(appctl.MEDIA):
    for fn in files:
        p = os.path.join(root, fn)
        allfiles.append(os.path.relpath(p, appctl.MEDIA))
        if fn.endswith(".part") or fn.endswith(".tmp"):
            leftovers.append(p)
        elif not fn.endswith(".jpg") and norm(p) not in expected_files:
            unexpected.append(os.path.relpath(p, appctl.MEDIA))
print("media files:")
for f in sorted(allfiles):
    print("  ", f)
check(not leftovers, "no .part/.tmp leftovers", f"leftover partial files: {leftovers}")
check(not unexpected, "no unexpected media files", f"unexpected media files: {unexpected}")
subs = db.execute("select rating_key,language,source,local_path from subtitles").fetchall()
print("subtitles rows:", len(subs))

# Ordering: first part request per item on the fake server (episodes must start in order).
first = {}
for line in open(os.path.join(appctl.SRV, "fakepms.log"), encoding="utf-8", errors="replace"):
    m = re.match(r"(\S+) PART (\d+) v\d+ ", line)
    if m and m.group(2) not in first:
        first[m.group(2)] = m.group(1)
order = sorted(first, key=lambda rk: first[rk])
print("first part request order:", [(rk, first[rk]) for rk in order])
eps = [rk for rk in order if gen.ITEMS[rk]["kind"] == "episode"]
check(eps == sorted(eps, key=lambda rk: gen.ITEMS[rk]["index"]), f"episodes started in order {eps}",
      f"episodes started out of order {eps}")
comp = [r[0] for r in sorted([d for d in dl.values() if d[4]], key=lambda d: d[4])]
print("completion order (remaining rows):", comp)

print("\nOK:")
for o in oks:
    print("  +", o)
print("FAILS:" if fails else "ALL OK")
for f in fails:
    print("  -", f)
