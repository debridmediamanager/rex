#!/usr/bin/env python3
"""A grid sorted by bitrate, resolution or duration reads no row from the state file (card 868).

A sponsor's rex on a VPS (2026-11-27): "When there's 40,000 movies and the user sorts by
something random (ie bitrate), it takes about 15 seconds to even begin displaying things", one
core maxed out. Those three sorts read each row's Media, which a row's hot fields did not hold,
so every page of the grid read and decoded every row of the library from the state file. On the
test host's 40,000 films pushed through the feed, a page of Plex Web's grid sorted by any of the
three took 2.4-3.6 s on unfixed main and every hot-field sort (title, date added, year) 0.04-0.15 s;
keeping the three keys beside the hot fields, 0.06-0.09 s (findings, "A grid sorted by bitrate").

The library here is pushed through the feed with a state file and the server restarted with a
1 MB row cache, so its rows are on disk as on that VPS. Every film is the same real probe
(`fixtures/zurg/entries.json`) with its resolution, codec, bitrate and duration varied, ties
and missing values included. The yardstick is the same grid sorted by `addedAt`, a hot field:
unfixed, the Media sorts cost 26-37 of it here (4,000 films), fixed 1-2; the bound is 3.

The orders must not change: the whole order of every sort the clients offer (`section_sorts.json`,
movies, both directions) and of a filtered one is hashed and compared with what unfixed main
answered for the same library (`fixtures/sort_media_orders.json`, `--record` writes it). A film
pushed after the start, the library's highest bitrate, tallest and longest, leads its three sorts.

    python3 tests/test_perf_sort_media.py [--record]
"""
import copy
import hashlib
import http.client
import json
import os
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from server_command import server_command
from test_ports import free_port

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
PROBE = json.load(open(os.path.join(HERE, "fixtures", "zurg", "entries.json")))["entries"]["movie"]["entry"]["media_info"]
ORDERS = os.path.join(HERE, "fixtures", "sort_media_orders.json")
MOVIES = int(os.environ.get("REX_PERF_SORT_MOVIES", "4000"))
ENV = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", REX_ROW_CACHE_MB="1",
           REX_PLEXTV_URL=os.environ.get("REX_PLEXTV_URL", "http://127.0.0.1:9"))
for name in ("REX_STATE", "REX_TOKEN"):
    ENV.pop(name, None)
HEADERS = {"X-Plex-Product": "Plex Web", "X-Plex-Version": "4.160.0", "X-Plex-Platform": "Chrome",
           "X-Plex-Client-Identifier": "perf-sort-media", "Accept": "application/json"}
SORTS = [entry["key"] for entry in json.load(open(os.path.join(ROOT, "data", "section_sorts.json")))["advanced"]["1"]
         if entry["key"] != "random"]
MEDIA_SORTS = ("mediaBitrate", "mediaHeight", "duration")
WORDS = ("the dark night last city river star house world blue red war love dead time man woman "
         "king queen game road ship girl boy fire ice stone moon sun shadow light ghost").split()
SIZES = [(720, 480), (1280, 720), (1920, 1080), (1920, 800), (3840, 2160), (3840, 1600)]
results = []


def check(name, ok, detail=""):
    results.append(bool(ok))
    print("%s  %s%s" % ("PASS" if ok else "FAIL", name, "" if ok else "  -- " + str(detail)[:600]), flush=True)


def item(rng, number, **video):
    """A film: the real probe with its picture, bitrate and length varied. Bitrates come in 500 kbit/s
    steps, so many tie; one in 25 has none, one in 31 no duration, one in 17 no date."""
    release = "Sort.Perf.Movie.%05d" % number
    path = "movies/%s/%s.mkv" % (release, release)
    info = copy.deepcopy(PROBE)
    stream = info["streams"][0]
    stream["width"], stream["height"] = SIZES[rng.randrange(len(SIZES))]
    stream["codec_name"] = rng.choice(["h264", "hevc", "hevc", "av1"])
    form = info.setdefault("format", {})
    form.pop("bit_rate", None)
    form.pop("duration", None)
    if number % 25:
        form["bit_rate"] = str(rng.randrange(1, 120) * 500000)
    if number % 31:
        form["duration"] = "%.6f" % rng.choice([5400, 6000, 7200, 7260, 8400, rng.randrange(1200, 12000)])
    form["size"] = str(rng.randrange(500, 80000) * 1000000)
    stream.update(video.pop("stream", {}))
    form.update(video.pop("format", {}))
    display = {"title": " ".join(rng.choice(WORDS) for _ in range(rng.randrange(1, 4))).title(),
               "summary": " ".join(rng.choice(WORDS) for _ in range(80))}
    if number % 17:
        display["date"] = "%04d-%02d-%02d" % (rng.randrange(1930, 2026), rng.randrange(1, 13), rng.randrange(1, 29))
    return {"id": path, "path": path, "name": release, "release": "movies/" + release, "media_info": info,
            "display": display}


def call(port, method, path, body=None, headers=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=900)
    try:
        began = time.time()
        connection.request(method, path, body=None if body is None else json.dumps(body),
                           headers=headers or {"Content-Type": "application/json", "Accept": "application/json"})
        response = connection.getresponse()
        return response.status, response.read(), time.time() - began
    finally:
        connection.close()


def start(catalog, state):
    port = free_port()
    process = subprocess.Popen(
        server_command("--port", port, "--catalog", catalog, "--state", state, "--assert-claimed", "--gdm", "off",
                       root=ROOT),
        cwd=ROOT, env=ENV, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(3000):
        if process.poll() is not None:
            break
        try:
            if call(port, "GET", "/identity")[0] == 200:
                return process, port
        except OSError:
            pass
        time.sleep(0.1)
    process.kill()
    raise SystemExit("server did not start")


def stop(process):
    process.send_signal(signal.SIGTERM)
    try:
        process.wait(timeout=300)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def grid(sort, start=0, size=50, extra=""):
    """Plex Web 4.160's movie grid (the recorded `includeCollections=...` listing) sorted."""
    return ("/library/sections/1/all?type=1&sort=%s%s&includeCollections=1&includeExternalMedia=1&includeAdvanced=1"
            "&includeMeta=1&X-Plex-Container-Start=%d&X-Plex-Container-Size=%d" % (sort.replace(":", "%3A"), extra, start, size))


def keys(port, path):
    status, body, took = call(port, "GET", path, headers=HEADERS)
    assert status == 200, (path, status, body[:200])
    return [row["ratingKey"] for row in json.loads(body)["MediaContainer"].get("Metadata", [])], took


def orders(port):
    """The whole order of every sort, hashed, with its first keys to read a difference by. Not
    `addedAt`'s: its values are the seconds each run's pushes land in."""
    answer = {}
    for sort in (sort for sort in SORTS if sort != "addedAt"):
        for spec in (sort, sort + ":desc"):
            for label, extra in (("", ""), (" year>=2000", "&year>=2000")):
                order, _ = keys(port, grid(spec, 0, MOVIES + 10, extra))
                answer[spec + label] = {"sha256": hashlib.sha256(",".join(order).encode()).hexdigest(),
                                        "count": len(order), "first": order[:8]}
    return answer


def timed(port, sort):
    return sorted(keys(port, grid(sort))[1] for _ in range(3))[1]


def main():
    record = "--record" in sys.argv[1:]
    directory = tempfile.mkdtemp(prefix="rex-perf-sort-")
    catalog, state = os.path.join(directory, "catalog.json"), os.path.join(directory, "rex.db")
    rng = random.Random(868)
    try:
        process, port = start(catalog, state)
        try:
            check("the source registers", call(port, "PUT", "/rex/sources/test", {"url": "http://127.0.0.1:9"})[0] == 200)
            created = 0
            for first in range(0, MOVIES, 500):
                status, body, _ = call(port, "POST", "/rex/feed/test/items",
                                       {"items": [item(rng, n) for n in range(first, min(first + 500, MOVIES))]})
                created += json.loads(body).get("created", 0) if status == 200 else 0
            check("%d movies are created" % MOVIES, created == MOVIES, created)
        finally:
            stop(process)

        # Restarted: the rows are in the state file now, as on the sponsor's VPS.
        process, port = start(catalog, state)
        try:
            listed = json.loads(call(port, "GET", grid("titleSort", 0, 0), headers=HEADERS)[1])["MediaContainer"]
            check("the restarted server lists every movie", listed.get("totalSize") == MOVIES, listed.get("totalSize"))
            got = orders(port)
            if record:
                json.dump({"_provenance": "test_perf_sort_media.py --record against unfixed main 718f21d5 on the "
                                          "test host, %d films (random.Random(868))" % MOVIES, "orders": got},
                          open(ORDERS, "w"), indent=1)
                print("recorded %s" % ORDERS)
            else:
                want = json.load(open(ORDERS))["orders"]
                differ = [spec for spec in want if got.get(spec) != want[spec]]
                check("every sort's whole order is unfixed main's (%d orders)" % len(want), not differ,
                      [(spec, got.get(spec, {}).get("first"), want[spec]["first"]) for spec in differ[:3]])
            unit = timed(port, "addedAt:desc")
            print("unit (the grid sorted by addedAt): %.3fs" % unit, flush=True)
            for sort in MEDIA_SORTS:
                for spec in (sort, sort + ":desc"):
                    took = timed(port, spec)
                    check("the grid sorted by %s costs under 3 units (%.3fs, %.1f)" % (spec, took, took / unit),
                          took < 3 * unit + 0.05, (took, unit))

            # A film written after the start: its keys are kept as it is written.
            new = item(random.Random(1), MOVIES, stream={"width": 7680, "height": 4320},
                       format={"bit_rate": "999000000", "duration": "99999.000000"})
            status, body, _ = call(port, "POST", "/rex/feed/test/items", {"items": [new]})
            check("a film pushed after the start is created", status == 200 and json.loads(body).get("created") == 1,
                  (status, body[:200]))
            newest = keys(port, grid("addedAt:desc", 0, 1))[0]
            for sort in MEDIA_SORTS:
                first = keys(port, grid(sort + ":desc", 0, 1))[0]
                check("it leads the grid sorted by %s:desc" % sort, first == newest, (first, newest))
        finally:
            stop(process)
    finally:
        shutil.rmtree(directory, ignore_errors=True)
    print("%d/%d checks passed" % (sum(results), len(results)))
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
