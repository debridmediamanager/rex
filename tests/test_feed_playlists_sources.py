#!/usr/bin/env python3
"""Two sources' playlists of one film, each its source's own.

A film two sources hold is one row, a version from each (`test_feed_versions.py`). What a source had
named on it (`playlists`, docs/feed-api.md) was one record for the whole row: the second source's list
replaced the first's, so the first could never take the film out of its playlist again, and a title
both named was made for the first source alone. Each source has its own record now:

* a list one source sends leaves the other's playlists as they are, and pushed again changes nothing;
* a title both name is a playlist of each;
* a source taking the film out empties its own and not the other's, across a restart too;
* one source's two releases of the film name their own likewise, and one that goes takes its own along.

    python3 tests/test_feed_playlists_sources.py
"""
import os
import shutil
import sys
import tempfile

import test_feed_fold_lists as L
import test_feed_versions as V
from test_feed import BYTES_TOKEN, MOUNT, Bytes, Server, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
OTHER = "/mnt/other"


def listed(server):
    """(title, its members' keys) of every playlist."""
    return sorted((row["title"], [member["ratingKey"] for member in server.rows("/playlists/%s/items" % row["ratingKey"])])
                  for row in server.rows("/playlists"))


def main():
    source = Bytes()
    first, second, third = V.item(0), V.item(1), V.item(0, "movies/127.Hours.2010.720p/127.Hours.2010.720p.mkv")
    third["hash"], third["name"] = "%040x" % 720, "127.Hours.2010.720p.mkv"
    second["file"] = "%s/%s" % (OTHER, second["path"])
    for pushed in (first, second, third, *L.PARTS):
        source.files.add("/dav/" + pushed["path"])
    port = serve(source.handler())
    work = tempfile.mkdtemp(prefix="rex-playlistsources-")
    V.catalog(work)

    def start():
        server = Server(work, port)
        server.request("/rex/sources/other", "PUT", {"url": "http://127.0.0.1:%d/dav" % port, "bearer": BYTES_TOKEN, "mount": OTHER},
                       {"Content-Type": "application/json"})
        return server

    server = start()

    def push(name, item, playlists):
        return server.feed("POST", "items", {"items": [dict(item, playlists=playlists)]}, source=name)[1]
    try:
        push("zurg", first, {"Zurgs": 1})
        push("other", second, {"Others": 1, "Both": 1})
        film = server.keys()[first["id"]]
        check("the two sources' releases are one film", len(V.movies(server)) == 1 and len(V.files(server.row(film))) == 2, V.files(server.row(film)))
        push("zurg", first, {"Zurgs": 1, "Both": 1})
        full = [("Both", [film]), ("Both", [film]), ("Others", [film]), ("Zurgs", [film])]
        check("each source's playlists hold it, a title both name one of each", listed(server) == full, listed(server))
        again = [push("zurg", first, {"Zurgs": 1, "Both": 1}), push("other", second, {"Others": 1, "Both": 1})]
        check("the same lists again change nothing", [body.get("unchanged") for body in again] == [1, 1] and listed(server) == full, (again, listed(server)))
        check("the row answers no field of rex's own", not [field for field in server.row(film) if field.startswith("_")], sorted(server.row(film)))
        server.stop()
        server = start()
        check("they survive a restart", listed(server) == full, listed(server))
        push("zurg", first, {})
        check("a source taking it out empties its own alone", listed(server) == [("Both", [film]), ("Others", [film])], listed(server))
        push("other", second, {"Both": 1})
        check("and the other can still take it out of one of its own", listed(server) == [("Both", [film])], listed(server))
        push("other", second, {})
        check("and of the last", listed(server) == [], listed(server))

        # One source's two releases, and the other's source deleted.
        push("other", second, {"Others": 1})
        server.feed("POST", "items", {"items": [dict(first, playlists={"One": 1, "Shared": 1}), dict(third, playlists={"Two": 1, "Shared": 1})]})
        check("one source's two releases are each in theirs", len(V.files(server.row(film))) == 3
              and listed(server) == [(title, [film]) for title in ("One", "Others", "Shared", "Two")], listed(server))
        push("zurg", first, {})
        check("one naming nothing leaves the other's", listed(server) == [(title, [film]) for title in ("Others", "Shared", "Two")], listed(server))
        push("zurg", first, {"One": 1})
        # An edition of its own is a film of its own, in the playlists its release names, and folds back.
        for named in ({}, {"playlists": {"Two": 1, "Shared": 1}}):
            server.feed("POST", "items", {"items": [dict(third, edition_title="Extended", **named)]})
            split = server.keys()[third["id"]]
            check("a release that is another edition now takes its entries along", split != film
                  and listed(server) == [("One", [film]), ("Others", [film]), ("Shared", [split]), ("Two", [split])], (split, listed(server)))
        server.feed("POST", "items", {"items": [dict(third, edition_title="")]})
        check("and brings them back", server.keys()[third["id"]] == film and listed(server) == [(title, [film]) for title in ("One", "Others", "Shared", "Two")],
              (server.keys()[third["id"]], listed(server)))
        status, body = server.feed("DELETE", "items", {"ids": [third["id"]]})
        check("a release removed takes its own playlists' entries along", status == 200 and len(V.files(server.row(film))) == 2
              and listed(server) == [("One", [film]), ("Others", [film])], (status, body, listed(server)))
        # The other source's alone: a film only it has, in the playlist the shared one is in.
        alone = dict(second, id="alone.mkv", path="movies/Alone/alone.mkv", file=OTHER + "/movies/Alone/alone.mkv", name="alone.mkv", release="Alone", hash="%040x" % 1)
        alone.pop("ids")
        push("other", alone, {"Others": 2})
        check("before the other source is deleted its playlist holds both", [len(held) for title, held in listed(server) if title == "Others"] == [2], listed(server))
        asked = server.request("/rex/sources/other", "DELETE")[1]
        gone, _ = server.request(asked["confirm"], "DELETE")
        # The second part of an episode, alone in a playlist, is another episode's after all.
        server.feed("POST", "items", {"items": [L.PARTS[0], dict(L.PARTS[1], playlists={"Parts": 1})]})
        keys = server.keys()
        episode = keys[L.PARTS[0]["id"]]
        check("an episode of two parts is in the playlist its second names", keys[L.PARTS[1]["id"]] == episode and ("Parts", [episode]) in listed(server), (keys, listed(server)))
        other = dict(L.PARTS[1], episode=L.PARTS[1]["episode"] + 1)
        other.pop("part")
        server.feed("POST", "items", {"items": [other]})
        moved = server.keys()[other["id"]]
        check("placed as another episode without a list, that part's place goes along", moved != episode and ("Parts", [moved]) in listed(server), (moved, listed(server)))
        server.feed("DELETE", "items", {"ids": [part["id"] for part in L.PARTS]})
        server.feed("POST", "items", {"items": [dict(other, playlists={})]})
        check("and so does a source deleted", gone == 200 and listed(server) == [("One", [film])], (gone, listed(server)))
        # A film in one source's trash and playlist that another source then brings: the playlist goes with its source.
        server.request("/rex/sources/late", "PUT", {"url": "http://127.0.0.1:%d/dav" % port, "bearer": BYTES_TOKEN, "mount": OTHER}, {"Content-Type": "application/json"})
        server.feed("DELETE", "items", {"ids": [first["id"]]})
        push("late", second, {"Late": 1})
        now = {row["id"]: row["ratingKey"] for row in server.feed("GET", "items", source="late")[1]["items"]}[second["id"]]
        check("before: a film back from the trash as another source's keeps its place", listed(server) == [("Late", [now]), ("One", [now])], (now, listed(server)))
        server.request(server.request("/rex/sources/zurg", "DELETE")[1]["confirm"], "DELETE")
        check("and the trashed one's playlist goes with its source", listed(server) == [("Late", [now])], listed(server))
        server.request(server.request("/rex/sources/late", "DELETE")[1]["confirm"], "DELETE")
        server.request("/rex/sources/zurg", "PUT", {"url": "http://127.0.0.1:%d/dav" % port, "bearer": BYTES_TOKEN, "mount": MOUNT}, {"Content-Type": "application/json"})
        push("zurg", first, {"One": 1})
        # A source that keeps no trash: its only film removed, the playlist it made for it goes.
        server.request("/rex/sources/zurg", "PUT", {"url": "http://127.0.0.1:%d/dav" % port, "bearer": BYTES_TOKEN, "mount": MOUNT, "trash": False},
                       {"Content-Type": "application/json"})
        status, body = server.feed("DELETE", "items", {"ids": [first["id"]]})
        check("a film removed for good leaves no empty playlist", body.get("deleted") == 1 and listed(server) == [], (body, listed(server)))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
