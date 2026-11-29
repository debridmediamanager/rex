#!/usr/bin/env python3
"""A request after a push walks no row the push wrote (2026-11-29).

Card 859's cleanup (`drop_pick_credentials`) took every row it looked at mutably, which marks the
row touched; `restamp_artwork`, run at the head of every request, looks at each touched row, so a
row once pushed was looked at by every request after it, for good. On a Core 2 Duo with 19,618
rows from zurg, `/identity` took 1.4 s of CPU under the runtime lock. Measured on the Mac with
5,000 movies pushed after a restart: unfixed `/identity` went from 0.6 ms to 37 ms and stayed
there; fixed, it stays under 1 ms. The bound is ten times its time before the push, plus 5 ms.

    python3 tests/test_perf_touched_rows.py
"""
import os
import shutil
import sys
import tempfile
import time

from test_perf_feed_listing import CHUNK, item, send, start, stop
from test_perf_listing_window import check, request, results

MOVIES = int(os.environ.get("REX_PERF_TOUCHED_MOVIES", "5000"))


def identity(port):
    return sorted(request(port, "/identity")[2] for _ in range(9))[4]


def push(port, size):
    for first in range(0, MOVIES, CHUNK):
        status, body, _ = send(port, "POST", "/rex/feed/test/items",
                               {"items": [dict(item(n), size=size + n) for n in range(first, min(first + CHUNK, MOVIES))]})
        if status != 200:
            raise SystemExit("a feed batch was refused: %s %s" % (status, body[:300]))


def main():
    directory = tempfile.mkdtemp(prefix="rex-perf-touched-")
    catalog, state = os.path.join(directory, "catalog.json"), os.path.join(directory, "rex.db")
    try:
        process, port = start(catalog, state, 64)
        try:
            status, _, _ = send(port, "PUT", "/rex/sources/test", {"url": "http://127.0.0.1:9", "mount": "/zurg"})
            check("the source registers", status == 200, status)
            push(port, 1000000)
        finally:
            stop(process)
        # Restarted, as the production server was, and pushed again: zurg's snapshot after a start.
        process, port = start(catalog, state, 16)
        try:
            before = identity(port)
            push(port, 7)
            time.sleep(1)
            after = identity(port)
            print("/identity before the push %.4fs, after %.4fs (%d movies)" % (before, after, MOVIES), flush=True)
            check("/identity after the push is under 10x before + 5 ms (%.4fs, %.4fs)" % (after, before),
                  after < 10 * before + 0.005, (after, before))
        finally:
            stop(process)
    finally:
        shutil.rmtree(directory, ignore_errors=True)
    print("%d/%d checks passed" % (sum(results), len(results)))
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
