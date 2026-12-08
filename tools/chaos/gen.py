"""Deterministic library + content generator shared by the fake PMS and the verifier."""
import hashlib
import random

MACHINE_ID = "fakepms0chaos0000000000000000001"
SHOW_RK = "100"
SEASON_RK = "101"
SHOW_TITLE = "Chaos Show"
MOVIE_RK = "2001"
MOVIE_TITLE = "Chaos Movie"
MOVIE_YEAR = 2020
N_EPISODES = 8
BLOCK = 65536


def ep_rk(n):
    return str(1000 + n)


def all_items():
    """rk -> dict(kind, title, index, part_id, size, sub_id)"""
    items = {}
    for n in range(1, N_EPISODES + 1):
        rk = ep_rk(n)
        size = 20_000_000 + (n * 7_777_777) % 40_000_000 + 12345 * n
        items[rk] = dict(kind="episode", title=f"Episode {n}", index=n, part_id=5000 + n,
                         size=size, sub_id=9000 + n)
    items[MOVIE_RK] = dict(kind="movie", title=MOVIE_TITLE, index=None, part_id=6001,
                           size=47_123_457, sub_id=9100)
    return items


ITEMS = all_items()
PART_TO_RK = {str(v["part_id"]): rk for rk, v in ITEMS.items()}
SUB_TO_RK = {str(v["sub_id"]): rk for rk, v in ITEMS.items()}


def block(rk, version, i):
    return random.Random(f"{rk}:{version}:{i}").randbytes(BLOCK)


def read_range(rk, version, a, b):
    """Yield content bytes [a, b] inclusive in pieces."""
    i = a // BLOCK
    pos = a
    while pos <= b:
        blk = block(rk, version, i)
        start = pos - i * BLOCK
        end = min(BLOCK, b - i * BLOCK + 1)
        yield blk[start:end]
        pos = (i + 1) * BLOCK
        i += 1


def sha256_of(rk, version, size=None):
    """sha256 of version `version` of rk's content; `size` overrides the size (shrunk file)."""
    size = ITEMS[rk]["size"] if size is None else size
    h = hashlib.sha256()
    for piece in read_range(rk, version, 0, size - 1):
        h.update(piece)
    return h.hexdigest()


def srt_for(rk):
    it = ITEMS[rk]
    return (f"1\r\n00:00:01,000 --> 00:00:04,000\r\nHello from {it['title']} ({rk})\r\n\r\n"
            f"2\r\n00:00:05,000 --> 00:00:08,000\r\nSecond line for {rk}\r\n\r\n").encode()
