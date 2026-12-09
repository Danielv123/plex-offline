"""Play-while-downloading scenario: the real exe + libmpv against the fake PMS serving a real,
playable video (mkrealmedia.py) over a throttled link. Results go to srv/playdl.json.

usage: python playdl.py [realmedia_dir] [--keep]
  Starts from a fresh data/media/srv state (wipes them unless --keep), then:
  1. enqueue the movie (normal queue) and E06 (real H.264 video) at a low rate cap;
  2. play E06 at ~5% downloaded; record the time to the first frames and the readiness estimate;
  3. seek forward past the downloaded part; record how fast playback recovers;
  4. pause; the download must keep running at full speed (buffer grows ahead of the playhead);
  5. hard-kill the app mid-play, restart, play again (partial file after a restart);
  5b. low disk space while playing: the player shows why the download paused, then resumes;
  6. drop the rate below the bitrate: the player buffers but must not fail; restore the rate;
  7. the download completes while playing: the stream switches to the final file;
  8. stop; the final file must be byte-exact; the movie was held while E06 played and continues after.
The mpv window is real (muted via data/mpv/mpv.conf); watch it or take screenshots meanwhile.
"""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time

import appctl
import gen
import scenarios

C = appctl.C
SID = gen.MACHINE_ID
RK = gen.ep_rk(6)
OTHER = gen.MOVIE_RK  # another show/movie: episodes of one show download one at a time
OUT = os.path.join(appctl.SRV, "playdl.json")
RATE = 100_000      # bytes/s; below the video's average bitrate (~156 KB/s)
SLOW = 30_000       # far below the bitrate: playback catches up with the download
T0 = time.time()
LOG = []


def say(msg, **kv):
    line = {"t": round(time.time() - T0, 1), "msg": msg}
    line.update(kv)
    LOG.append(line)
    print(json.dumps(line), flush=True)


def shot(name):
    """Optional player screenshots: PLAYDL_SHOTS=<dir> and PLAYDL_WINCAP=<script title out.png>."""
    d, cap = os.environ.get("PLAYDL_SHOTS"), os.environ.get("PLAYDL_WINCAP")
    if d and cap:
        subprocess.run([sys.executable, cap, "Episode 6 - Plex Offline",
                        os.path.join(d, f"{round(time.time() - T0):03d}_{name}.png")],
                       capture_output=True)


def rate(bps):
    appctl.pms(f"/_ctl/faults?on=0&rate_bps={bps}")


def player():
    return appctl.api("GET", "/api/player")


def dl(rk):
    for d in appctl.api("GET", "/api/downloads"):
        if d["rating_key"] == rk:
            return d
    return None


def served(rk):
    return appctl.pms("/_ctl/served")["per_rk"].get(rk, 0)


def brief(p):
    d = p.get("download") or {}
    return {"active": p.get("active"), "source": p.get("source"), "pos": p.get("position_ms"),
            "paused": p.get("paused"), "buffering": p.get("buffering"),
            "have": d.get("have_bytes"), "ahead": d.get("ahead_bytes"), "focus": d.get("focus_bytes"),
            "speed": d.get("speed_bps"), "complete": d.get("complete"), "message": d.get("message")}


def wait(cond, timeout, every=0.5, what=""):
    t = time.time()
    last = None
    while time.time() - t < timeout:
        try:
            last = cond()
        except Exception:  # noqa: BLE001 - app restarting etc.
            last = None
        if last:
            return last, round(time.time() - t, 1)
        time.sleep(every)
    raise RuntimeError(f"timeout waiting for {what}")


def play(from_start=False):
    r = appctl.api("POST", "/api/play", {"server_id": SID, "rating_key": RK, "from_start": from_start})
    say("play", response=r)
    if not r.get("ok", True):
        raise RuntimeError(f"play refused: {r}")


def fresh(real):
    appctl.kill()
    appctl.pms_kill()
    for d in (appctl.DATA, appctl.MEDIA, appctl.SRV):
        shutil.rmtree(d, ignore_errors=True)
    appctl.pms_start(real)
    rate(RATE)
    appctl.start()
    appctl.wait_api()
    appctl.stop_graceful()
    subprocess.run([sys.executable, os.path.join(C, "setupdb.py")], check=True, capture_output=True)
    import sqlite3
    db = sqlite3.connect(os.path.join(appctl.DATA, "plex-offline.db"))
    s = json.loads(db.execute("SELECT value FROM kv WHERE key='settings'").fetchone()[0])
    s["autoplay_next"] = False  # the scenario ends on E06; don't stream E07 afterwards
    db.execute("UPDATE kv SET value=? WHERE key='settings'", (json.dumps(s),))
    db.commit()
    db.close()
    os.makedirs(os.path.join(appctl.DATA, "mpv"), exist_ok=True)
    with open(os.path.join(appctl.DATA, "mpv", "mpv.conf"), "w") as f:
        f.write("mute=yes\n")
    appctl.start()
    appctl.wait_api()


def main():
    real = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 and not sys.argv[1].startswith("--")
                           else os.path.join(C, "realmedia"))
    src = os.path.join(real, json.load(open(os.path.join(real, "manifest.json")))[RK]["file"])
    want = hashlib.sha256(open(src, "rb").read()).hexdigest()
    size = os.path.getsize(src)
    res = {"rate_bps": RATE, "size": size}
    if "--keep" not in sys.argv:
        fresh(real)
    say("app up", size=size)

    # 1. Normal queue item first, then the video.
    appctl.api("POST", "/api/downloads", {"server_id": SID, "rating_key": OTHER})
    appctl.api("POST", "/api/downloads", {"server_id": SID, "rating_key": RK})
    d, secs = wait(lambda: (x := dl(RK)) and x["bytes_received"] >= size * 0.05 and x, 300,
                   what="5% of E06")
    res["readiness_at_5pct"] = d.get("readiness")
    say("5% downloaded", received=d["bytes_received"], readiness=d.get("readiness"))

    # 2. Play.
    play()
    _, res["first_frames_secs"] = wait(lambda: player().get("position_ms", 0) > 1500, 120,
                                       what="playback start")
    p = player()
    say("playing", **brief(p))
    shot("playing")
    res["source_first_play"] = p.get("source")
    other0 = served(OTHER)
    time.sleep(8)
    res["other_served_while_watched"] = served(OTHER) - other0
    say("normal queue while watched", other_bytes=res["other_served_while_watched"])

    # 3. Seek forward past the downloaded part (40 s of 75).
    p = player()
    dur = p.get("duration_ms") or 75000
    target = int(dur * 0.53)
    say("seek", to_ms=target, **brief(p))
    appctl.api("POST", "/api/player/seek", {"position_ms": target})
    time.sleep(2)
    shot("seeking")
    saw_buffering = False

    def resumed():
        nonlocal saw_buffering
        q = player()
        saw_buffering = saw_buffering or bool(q.get("buffering"))
        return q.get("position_ms", 0) > target + 1500 and q

    p, res["seek_recovery_secs"] = wait(resumed, 120, what="playback after seek")
    res["seek_buffering_seen"] = saw_buffering
    say("resumed after seek", **brief(p))
    shot("after_seek")

    # 4. Pause: the download must keep going at the full rate.
    appctl.api("POST", "/api/player/pause", {"paused": True})
    time.sleep(1)
    a0, s0, t0 = (player().get("download") or {}).get("ahead_bytes", 0), served(RK), time.time()
    time.sleep(10)
    shot("paused")
    time.sleep(10)
    p = player()
    a1, s1 = (p.get("download") or {}).get("ahead_bytes", 0), served(RK)
    res["paused"] = {"ahead_before": a0, "ahead_after": a1,
                     "served_bps": round((s1 - s0) / (time.time() - t0)), "rate_cap": RATE}
    say("paused 20s", **res["paused"])
    appctl.api("POST", "/api/player/pause", {"paused": False})
    time.sleep(3)

    # 5. Kill mid-play, restart, play again.
    p = player()
    say("kill mid-play", **brief(p))
    res["pos_before_kill"] = p.get("position_ms")
    res["complete_before_kill"] = bool((p.get("download") or {}).get("complete"))
    appctl.kill()
    have_before = (p.get("download") or {}).get("have_bytes")
    appctl.start()
    appctl.wait_api()
    d = dl(RK)
    say("restarted", state=d["state"], received=d["bytes_received"], have_before_kill=have_before)
    rate(SLOW)
    play()
    p, res["first_frames_after_restart_secs"] = wait(
        lambda: (q := player()).get("active") and q.get("position_ms", 0) > 0 and q, 120,
        what="playback after restart")
    res["source_after_restart"] = p.get("source")
    say("playing after restart", **brief(p))
    shot("after_restart")

    # 5b. Low disk space while playing: the download pauses, the player says why and stays up.
    st = appctl.api("GET", "/api/settings")
    old_min = st["min_free_space_mb"]
    st["min_free_space_mb"] = shutil.disk_usage(appctl.MEDIA).free // (1 << 20) + 1_000_000
    appctl.api("PUT", "/api/settings", st)
    p, _ = wait(lambda: (q := player()).get("active") and (q.get("download") or {}).get("message")
                and q, 120, what="low-space message in the player")
    res["lowspace_message"] = p["download"]["message"]
    say("low space", **brief(p))
    time.sleep(3)
    shot("low_space")
    st = appctl.api("GET", "/api/settings")
    st["min_free_space_mb"] = old_min
    appctl.api("PUT", "/api/settings", st)
    p, res["lowspace_resume_secs"] = wait(
        lambda: (q := player()).get("active") and not (q.get("download") or {}).get("message")
        and (q.get("download") or {}).get("speed_bps", 0) > 0 and q, 120, what="resume after low space")
    say("space back", **brief(p))

    # 6. Slow link: playback catches up; the player buffers and stays alive.
    def buffering():
        q = player()
        if not q.get("active"):
            raise SystemExit(f"player stopped while slow: {q}")
        return q.get("buffering") and q

    try:
        p, secs = wait(buffering, 90, what="buffering")
        res["buffering_on_slow_link"] = True
        say("buffering (as expected)", after_secs=secs, **brief(p))
        shot("buffering")
        time.sleep(10)
        p = player()
        res["alive_while_buffering"] = bool(p.get("active"))
        say("still buffering", **brief(p))
    except RuntimeError:
        res["buffering_on_slow_link"] = False
        say("no buffering seen on the slow link", **brief(player()))
    rate(RATE * 4)
    pos = player().get("position_ms", 0)
    p, res["recovery_after_slow_secs"] = wait(
        lambda: (q := player()).get("position_ms", 0) > pos + 1500 and not q.get("buffering") and q,
        120, what="recovery after slow link")
    say("recovered", **brief(p))
    shot("recovered")

    # 7. Completion while playing: the stream moves to the final file.
    d, _ = wait(lambda: (x := dl(RK)) and x["state"] == "completed" and x, 300, what="completion")
    say("download completed")
    pos = player().get("position_ms", 0)
    time.sleep(3)
    p = player()
    res["playing_after_completion"] = bool(p.get("active")) and p.get("position_ms", 0) > pos
    say("after completion", **brief(p))
    shot("after_completion")
    appctl.api("POST", "/api/player/stop")

    # 8. Byte-exact; normal queue continues.
    path = scenarios.expected_path(RK)
    got = hashlib.sha256(open(path, "rb").read()).hexdigest()
    res["sha256_ok"] = got == want
    o0 = served(OTHER)
    time.sleep(8)
    res["other_served_after"] = served(OTHER) - o0
    say("final", sha_ok=res["sha256_ok"], other_after=res["other_served_after"])
    res["pass"] = bool(
        res["sha256_ok"]
        and not res["complete_before_kill"]
        and res["source_first_play"] == "partial"
        and res["source_after_restart"] == "partial"
        and res["paused"]["ahead_after"] > res["paused"]["ahead_before"]
        and res["paused"]["served_bps"] > RATE * 0.7
        and res["other_served_while_watched"] < 200_000
        and res["other_served_after"] > 0
        and res.get("alive_while_buffering", True)
        and "space" in res.get("lowspace_message", "").lower()
        and res["playing_after_completion"])
    res["log"] = LOG
    with open(OUT, "w") as f:
        json.dump(res, f, indent=1)
    print(json.dumps({k: v for k, v in res.items() if k != "log"}, indent=1))
    print("PASS" if res["pass"] else "FAIL")


if __name__ == "__main__":
    main()
