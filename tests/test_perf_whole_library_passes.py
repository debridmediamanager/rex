#!/usr/bin/env python3
"""Requests that answer little do not read, copy or sort the whole library (2026-12-25).

119,223 GETs of the production server's log, their shapes replayed against a copy of its library
(50,084 rows, 5,175 films) and weighted by how often clients sent each: `/media/providers`, 36% of
them, was half of all the time spent. Each of these held the runtime lock, so every other request
waited for it (`/identity` 480 to 660 ms on an M5, seconds on the server):

- `/media/providers` built every playlist's row, a smart "All Music" list's members copied, to read
  whether one is a video list (29 ms -> 0.5);
- a search built the same rows to test their titles;
- a page, or the count (`Size=0`), of a show library's episodes in their default order looked up
  the show and season of both sides of every comparison of the sort (433 ms -> 30);
- a movie library's Unplayed page read and projected every unplayed film (620 ms -> 5);
- a genre filter and the genre axis parsed every film whole to read its genres (417 -> 92, 448 -> 75).

The library is `test_perf_section_hubs.py`'s with 2,400 more films, synthetic because the production
server's cannot be checked into a public repository. It is served from the state file with a 1 MB row
cache, as a library larger than its cache is. The unit is a page of the same films sorted by a hot
field, so a slower host moves the bounds with it. What each request answers is checked too.

    python3 tests/test_perf_whole_library_passes.py
"""
import json
import os
import shutil
import sys
import tempfile
import urllib.parse

os.environ["REX_ROW_CACHE_MB"] = "1"

from test_perf_section_hubs import catalog as hubs_catalog
from test_perf_sort_media import call, start, stop

PAGE = "&X-Plex-Container-Start=%d&X-Plex-Container-Size=%d"
HEADERS = {"X-Plex-Product": "Plex Web", "X-Plex-Client-Identifier": "perf-passes", "Accept": "application/json"}
MORE = 2400
SEARCH = 1.5
results = []


def check(name, ok, detail=""):
    results.append(bool(ok))
    print("%s  %s%s" % ("PASS" if ok else "FAIL", name, "" if ok else "  -- " + str(detail)[:600]), flush=True)


def catalog(directory):
    path, _ = hubs_catalog(directory)
    data = json.load(open(path))
    films = [row for row in data["items"] if row["ratingKey"].startswith("5000")]
    for number in range(MORE):
        own = str(600000 + number)
        data["items"].append(dict(films[number % len(films)], ratingKey=own, key="/library/metadata/" + own,
                                  guid="plex://movie/%024x" % int(own), title="More %04d" % number,
                                  titleSort="More %04d" % number, viewCount=number % 3))
    # Episodes keyed against their order, so a listing sorted by show alone is not in it.
    first = next(at for at, row in enumerate(data["items"]) if row["type"] == "episode")
    data["items"][first:] = sorted(data["items"][first:], key=lambda row: -int(row["ratingKey"]))
    json.dump(data, open(path, "w"))
    return path, data["items"]


def get(port, path):
    runs = sorted((call(port, "GET", path, headers=HEADERS) for _ in range(5)), key=lambda run: run[2])
    for status, body, _ in runs:
        assert status == 200, (path, status, body[:200])
    _, body, took = runs[0]  # the fastest: a busy host only ever adds time
    return json.loads(body)["MediaContainer"], took


def keys(container):
    return [row["ratingKey"] for row in container.get("Metadata", [])]


def run(port, rows):
    movies = [row for row in rows if row["type"] == "movie" and str(row["librarySectionID"]) == "1"]
    by_key = {row["ratingKey"]: row for row in rows}
    _, unit = get(port, "/library/sections/1/all?type=1&sort=addedAt:desc" + PAGE % (0, 50))
    print("unit (a page of %d films by date added): %.4fs" % (len(movies), unit), flush=True)

    def bound(name, took, units):
        check("%s costs under %s units (%.4fs, %.1f)" % (name, units, took, took / unit), took < units * unit, took)

    before, _ = get(port, "/media/providers")
    machine = get(port, "/identity")[0]["machineIdentifier"]
    uri = "server://%s/com.plexapp.plugins.library/library/sections/2/all?type=4" % machine
    status, body, _ = call(port, "POST", "/playlists?type=video&title=Every%20Episode&smart=1&uri="
                           + urllib.parse.quote(uri, safe=""), headers=HEADERS)
    check("a smart playlist of every episode is made", status == 200, (status, body[:200]))

    def sources(container):
        content = next(feature for feature in container["MediaProvider"][0]["Feature"] if feature["type"] == "content")
        return [entry.get("id") or entry.get("title") for entry in content["Directory"]]

    after, took = get(port, "/media/providers")
    check("/media/providers lists Playlists once a video one exists",
          "playlists" not in sources(before) and sources(after) == sources(before) + ["playlists"], sources(after))
    bound("/media/providers beside it", took, 0.5)
    _, took = get(port, "/hubs/search?query=firefly&limit=10")
    bound("a search naming no playlist", took, SEARCH)
    listed, _ = get(port, "/playlists")
    episodes = [row for row in rows if row["type"] == "episode" and str(row["librarySectionID"]) == "2"]
    check("the playlist counts every episode",
          [row["leafCount"] for row in listed["Metadata"] if row["title"] == "Every Episode"] == [len(episodes)])

    def order(row):
        season, show = by_key[row["parentRatingKey"]], by_key[row["grandparentRatingKey"]]
        return show["title"], int(season.get("index", 0)), int(row.get("index", 0))

    count, took = get(port, "/library/sections/2/all?type=4" + PAGE % (0, 0))
    check("the episode count is every episode's", count["totalSize"] == len(episodes), count.get("totalSize"))
    # Against the same count under a sort that breaks its ties in that very order.
    _, tied = get(port, "/library/sections/2/all?type=4&sort=year" + PAGE % (0, 0))
    check("it costs under 1.5 of the count sorted by year (%.4fs, %.1f)" % (took, took / tied), took < 1.5 * tied, (took, tied))
    page, _ = get(port, "/library/sections/2/all?type=4" + PAGE % (1000, 200))
    want = sorted(map(order, episodes))[1000:1200]
    check("a page of them is in show, season and episode order", [order(by_key[key]) for key in keys(page)] == want)

    page, took = get(port, "/library/sections/1/unwatched?type=1" + PAGE % (100, 50))
    unplayed = sorted((row for row in movies if not row.get("viewCount")),
                      key=lambda row: (row.get("titleSort") or row["title"]).lower())
    check("an Unplayed page is that window of the unplayed films by title",
          page["totalSize"] == len(unplayed) and page["offset"] == 100
          and [by_key[key]["title"] for key in keys(page)] == [row["title"] for row in unplayed[100:150]],
          (page.get("totalSize"), len(unplayed), keys(page)[:4]))
    bound("an Unplayed page", took, 4)

    def films(name):
        return sorted(row["ratingKey"] for row in movies if any(tag["tag"] == name for tag in row.get("Genre", [])))

    genres = {tag["tag"] for row in movies for tag in row.get("Genre", [])}
    axis, axis_took = get(port, "/library/sections/1/genre?type=1")
    check("the genre axis lists every genre by name",
          [entry["title"] for entry in axis["Directory"]] == sorted(genres), sorted(genres))
    ids = {entry["title"]: entry["key"] for entry in axis["Directory"] if entry["key"] != "None"}
    rarest = min(ids, key=lambda name: len(films(name)))
    everything, _ = get(port, "/library/sections/1/all?type=1&genre=%s" % ids[rarest])
    check("a genre filter finds each of its films", sorted(keys(everything)) == films(rarest), len(keys(everything)))
    _, took = get(port, "/library/sections/1/all?type=1&genre=%s" % ids[rarest] + PAGE % (0, 50))
    # Against the pass the filter replaced: every film of the library read whole.
    _, whole = get(port, "/library/sections/1/resolution?type=1")
    for name, spent in (("the genre axis", axis_took), ("a page filtered by genre", took)):
        check("%s costs under half of reading every film whole (%.4fs, %.2f)" % (name, spent, spent / whole),
              spent < whole / 2, (spent, whole))


def main():
    directory = tempfile.mkdtemp(prefix="rex-perf-passes-")
    state = os.path.join(directory, "rex.db")
    try:
        path, rows = catalog(directory)
        process, port = start(path, state)
        # A write saves the state; the restart then serves the rows from it.
        call(port, "PUT", "/:/scrobble?key=500001&identifier=com.plexapp.plugins.library", headers=HEADERS)
        stop(process)
        rows = [dict(row, viewCount=1) if row["ratingKey"] == "500001" else row for row in rows]
        process, port = start(path, state)
        try:
            run(port, rows)
        finally:
            stop(process)
    finally:
        shutil.rmtree(directory, ignore_errors=True)
    print("%d/%d passed" % (sum(results), len(results)))
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
