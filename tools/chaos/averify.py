"""verify.py for the Android app (needs `adb root`; reads the app's DB and files on the device).

usage: python averify.py <serial> <pms_statedir> --expect RK,.. [--deleted RK,..] [--scrobble-once RK]

Checks: expected downloads completed, sha256 (on the device) equal to the generator's content for
the server's current version/size, sidecar .en.srt present and correct; deleted items watched
locally and on the server with their files gone; exactly one scrobble for the offline-watched item
and no other scrobbles/unscrobbles; no dirty watch states; no .part/.tmp leftovers; episodes first
requested in episode order; no crashes/ANRs of the app in dropbox or tombstones.
"""
import argparse
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import android as A  # noqa: E402
import gen  # noqa: E402

ap = argparse.ArgumentParser()
ap.add_argument("serial")
ap.add_argument("statedir")
ap.add_argument("--expect", default="")
ap.add_argument("--deleted", default="")
ap.add_argument("--scrobble-once", default="")
ap.add_argument("--manual", default="", help="episodes enqueued by hand (not part of the order check)")
ap.add_argument("--since", default="", help="ignore tombstones older than this (YYYY-MM-DD HH:MM)")
args = ap.parse_args()
split = lambda s: [x for x in s.split(",") if x]  # noqa: E731
S = args.serial
state = json.load(open(os.path.join(args.statedir, "state.json")))
oks, fails = [], []


def check(cond, ok, bad):
    (oks if cond else fails).append(ok if cond else bad)


def rows(q):
    return [line.split("|") for line in A.sql(S, q).splitlines() if line]


dl = {r[0]: r for r in rows("select rating_key,state,bytes_done,bytes_total,error from downloads")}
items = {r[0]: r for r in rows("select rating_key,local_path from items")}
watch = {r[0]: r for r in rows("select rating_key,watched,view_count,dirty from watch_state")}
print("downloads:", {k: v[1:4] for k, v in dl.items()})

shas = A.sha_check(S, split(args.expect), args.statedir)
for rk in split(args.expect):
    d = dl.get(rk)
    check(d is not None and d[1] == "completed", f"{rk}: completed", f"{rk}: download {d}")
    want = A.episode_path(rk)
    lp = items.get(rk, [rk, ""])[1]
    check(lp == want, f"{rk}: path ok", f"{rk}: local_path {lp!r} (want {want})")
    r = shas[rk]
    check(r["sha_ok"], f"{rk}: sha256 ok (v{r['version']})", f"{rk}: SHA MISMATCH {r}")
    check(r["srt_ok"], f"{rk}: sidecar srt ok", f"{rk}: sidecar srt missing/wrong")

files = A.files(S)
names = [n for _, n in files]
for rk in split(args.deleted):
    w = watch.get(rk)
    check(w is not None and w[1] == "1", f"{rk}: watched locally", f"{rk}: not watched locally {w}")
    check(state["watch"][rk]["viewCount"] >= 1, f"{rk}: watched on server", f"{rk}: not watched on server")
    d = dl.get(rk)
    check(d is None or d[1] != "completed", f"{rk}: download row cleaned up", f"{rk}: still completed")
    stem = os.path.splitext(os.path.basename(A.episode_path(rk)))[0]
    left = [n for n in names if os.path.basename(n).startswith(stem)]
    check(not left, f"{rk}: files deleted", f"{rk}: files left {left}")

once = split(args.scrobble_once)
for rk in once:
    n = state["counts"]["scrobble"].get(rk, 0)
    check(n == 1, f"{rk}: scrobbled exactly once", f"{rk}: scrobbled {n} times")
others = {k: v for k, v in state["counts"]["scrobble"].items() if k not in once}
check(not others, "no other scrobbles", f"unexpected scrobbles {others}")
check(not state["counts"]["unscrobble"], "no unscrobbles", f"unscrobbles {state['counts']['unscrobble']}")
dirty = {k: v for k, v in watch.items() if v[3] not in ("0", "")}
check(not dirty, "no dirty watch states", f"dirty watch states {dirty}")
left = [n for n in names if n.endswith(".part") or n.endswith(".tmp")]
check(not left, "no .part/.tmp leftovers", f"leftovers {left}")
print("media files:", sorted(os.path.relpath(n, A.MEDIA) for n in names))

first = {}
for line in open(os.path.join(args.statedir, "fakepms.log"), encoding="utf-8", errors="replace"):
    m = re.match(r"(\S+) PART (\d+) v\d+ ", line)
    if m and m.group(2) not in first:
        first[m.group(2)] = m.group(1)
order = sorted(first, key=lambda rk: first[rk])
eps = [rk for rk in order if gen.ITEMS[rk]["kind"] == "episode"]
print("first part request order:", [(rk, first[rk]) for rk in order])
rule_eps = [rk for rk in eps if not args.manual or rk not in split(args.manual)]
check(rule_eps == sorted(rule_eps, key=lambda rk: gen.ITEMS[rk]["index"]), f"rule episodes started in order {rule_eps}",
      f"rule episodes started out of order {rule_eps}")

crash = A.sh(S, "dumpsys dropbox --print 2>/dev/null | grep -B2 -A6 'app.plexoffline' | "
                "grep -E 'data_app_(crash|anr|native_crash)|^Process: app.plexoffline' | head -20")
tomb = A.sh(S, "for f in $(grep -l app.plexoffline /data/tombstones/* 2>/dev/null); do "
                "echo \"$(date -r $f '+%Y-%m-%d %H:%M') $f\"; done")
tomb = "\n".join(t for t in tomb.splitlines() if t.strip() and t[:16] >= args.since)
check(not crash.strip(), "no app crash/ANR in dropbox", f"dropbox: {crash.strip()}")
check(not tomb.strip(), "no app tombstones", f"tombstones: {tomb.strip()}")

print("\nOK:")
for o in oks:
    print("  +", o)
print("FAILS:" if fails else "ALL OK")
for f in fails:
    print("  -", f)
