#!/usr/bin/env python3
"""Two rows a source's correction makes one title keep their places in playlists and collections.

A rex user's My Name Is Earl S3E6 is two files, pushed as two whole episodes on one number: two rows,
beside another release's whole episode. The source now sends them as `part`s 1 and 2, and rex folds the
second row into the first (`feed::fold_versions`). It retired the absorbed row as a merge a person
makes does, which takes its playlist entries and collection memberships with it on a real PMS
(`fixtures/merge_playlist_s43.json`): a list naming only that row was left empty, by a correction
nobody in Plex asked for. The survivor takes those places now:

* an entry keeps its position and its playlistItemID, and a list holding both rows keeps the survivor's;
* a collection keeps the title, its count and its tag on the survivor;
* a show whose last episode is re-placed under a show already here likewise (fun's Monster);
* a collection Plex's agent made is the agent's to fill: The Matrix's does not follow a corrected film;
* a film re-placed onto one already here likewise;
* what the source named itself (`playlists`, `collections`) stays the source's to take back;
* a merge a person makes still drops the entry, as measured.

`fixtures/feed/fold_lists_earl_1228.json` holds the user's two items (its `_about` says what is a
stand-in); the film is `duplicate_releases.json`'s two releases of 127 Hours.

    python3 tests/test_feed_fold_lists.py
"""
import json
import os
import shutil
import sys
import tempfile
import urllib.parse

import test_auto_collections as A
import test_feed_episode_other_show as E
import test_feed_parts as P
import test_feed_versions as V
from test_feed import Bytes, Server, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = json.load(open(os.path.join(HERE, "fixtures", "feed", "fold_lists_earl_1228.json")))
PARTS = [P.item(entry) for entry in FIXTURE["parts"]]
UNNUMBERED = [P.item(entry, part=None) for entry in FIXTURE["parts"]]
WHOLE = P.item(FIXTURE["whole"])
OTHERS = P.HIQVE


def make(server, kind, title, keys):
    """A playlist or a collection of `keys`, as Plex Web's Add to... makes one."""
    machine = server.request("/identity")[1]["MediaContainer"]["machineIdentifier"]
    query = {"title": title, "smart": "0",
             "uri": "server://%s/com.plexapp.plugins.library/library/metadata/%s" % (machine, ",".join(keys))}
    row = server.row(keys[0])
    if kind == "playlist":
        query["type"] = "video"
    else:
        query.update(type=str(["movie", "show", "season", "episode"].index(row["type"]) + 1), sectionId=str(row["librarySectionID"]))
    status, body = server.request("/%s?%s" % ("playlists" if kind == "playlist" else "library/collections",
                                              urllib.parse.urlencode(query)), "POST")
    return body["MediaContainer"]["Metadata"][0]["ratingKey"] if status == 200 else None


def entries(server, playlist):
    return [(row["ratingKey"], row["playlistItemID"]) for row in server.rows("/playlists/%s/items" % playlist)]


def members(server, collection):
    return [row["ratingKey"] for row in server.rows("/library/collections/%s/children" % collection)]


def count(server, collection):
    return int((server.rows("/library/collections/%s" % collection) or [{}])[0].get("childCount") or 0)


def tags(server, key):
    return sorted(tag["tag"].lower() for tag in server.row(key).get("Collection") or [])


def titled(server, path, title):
    return next((row["ratingKey"] for row in server.rows(path) if row["title"] == title), None)


def episodes(port):
    work = tempfile.mkdtemp(prefix="rex-foldlists-")
    server = P.start(work, port)
    try:
        for pushed in (UNNUMBERED[0], WHOLE, UNNUMBERED[1], *OTHERS):
            server.feed("POST", "items", {"items": [pushed]})
        keys = server.keys()
        kept, gone = keys[PARTS[0]["id"]], keys[PARTS[1]["id"]]
        x, y = (keys[other["id"]] for other in OTHERS)
        check("before: Earl's two files are two rows, the other release a version of the first",
              kept != gone and keys[WHOLE["id"]] == kept, keys)
        orders = {"only": [gone], "middle": [x, gone, y], "after": [kept, x, gone], "before": [gone, x, kept], "neither": [x, y]}
        playlists = {name: make(server, "playlist", "P " + name, order) for name, order in orders.items()}
        collections = {name: make(server, "collection", "C " + name, order) for name, order in orders.items()}
        was = {name: dict(entries(server, playlist)) for name, playlist in playlists.items()}
        check("before: every list holds what it was made of", all([key for key, _ in entries(server, playlists[name])] == order
              and members(server, collections[name]) == order for name, order in orders.items()), was)

        status, body = server.feed("POST", "items", {"items": PARTS})
        now = server.keys()
        check("the correction folds the second file's row into the first",
              status == 200 and now[PARTS[1]["id"]] == kept and now[PARTS[0]["id"]] == kept and not server.row(gone), (body, now))

        want = {"only": [(kept, was["only"][gone])],
                "middle": [(x, was["middle"][x]), (kept, was["middle"][gone]), (y, was["middle"][y])],
                "after": [(kept, was["after"][kept]), (x, was["after"][x])],
                "before": [(x, was["before"][x]), (kept, was["before"][kept])],
                "neither": [(x, was["neither"][x]), (y, was["neither"][y])]}

        def lists_hold(label):
            for name in orders:
                check("%s: playlist %r" % (label, name), entries(server, playlists[name]) == want[name],
                      (entries(server, playlists[name]), want[name]))
                held = [key for key, _ in want[name]]
                check("%s: collection %r, and its count" % (label, name),
                      members(server, collections[name]) == held and count(server, collections[name]) == len(held),
                      (members(server, collections[name]), count(server, collections[name]), held))
            check("%s: the episode carries the tag of every collection it is in" % label,
                  tags(server, kept) == ["c after", "c before", "c middle", "c only"], tags(server, kept))

        lists_hold("folded")
        status, body = server.feed("POST", "items", {"items": PARTS})
        check("the parts pushed again change nothing", body.get("unchanged") == 2, body)
        server.stop()
        server = Server(work, port)
        lists_hold("after a restart")

        entry = want["middle"][1][1]
        status, _ = server.request("/playlists/%s/items/%s" % (playlists["middle"], entry), "DELETE")
        check("the entry a client held is still one it can remove",
              status == 200 and [key for key, _ in entries(server, playlists["middle"])] == [x, y], (status, entries(server, playlists["middle"])))
        # A merge a person makes is a real PMS's: the absorbed row's entry goes.
        status, _ = server.request("/library/metadata/%s/merge?ids=%s" % (x, y), "PUT")
        check("a person's merge still drops the absorbed row's entry",
              status == 200 and [key for key, _ in entries(server, playlists["neither"])] == [x], (status, entries(server, playlists["neither"])))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


def source_named(port):
    """The source's own playlist, named by the file whose row is absorbed."""
    work = tempfile.mkdtemp(prefix="rex-foldlists-")
    server = P.start(work, port)
    try:
        server.feed("POST", "items", {"items": [UNNUMBERED[0]]})
        server.feed("POST", "items", {"items": [dict(UNNUMBERED[1], playlists={"Tonight": 1})]})
        server.feed("POST", "items", {"items": PARTS})
        kept = server.keys()[PARTS[0]["id"]]
        tonight = titled(server, "/playlists", "Tonight")
        check("source: its playlist keeps the episode", [key for key, _ in entries(server, tonight)] == [kept], entries(server, tonight))
        status, body = server.feed("POST", "items", {"items": [dict(PARTS[1], playlists={"Tonight": 1})]})
        check("source: the same list again changes nothing",
              body.get("unchanged") == 1 and [key for key, _ in entries(server, tonight)] == [kept], (body, entries(server, tonight)))
        server.feed("POST", "items", {"items": [dict(PARTS[1], playlists={})]})
        check("source: taken out of it, the emptied playlist goes", titled(server, "/playlists", "Tonight") is None, server.rows("/playlists"))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


def film(port):
    """A release its source had not placed, in lists of its own, placed as a film already here."""
    work = tempfile.mkdtemp(prefix="rex-foldlists-")
    V.catalog(work)
    server = Server(work, port)
    try:
        here, late = V.item(0), V.item(1)
        unplaced = {key: value for key, value in late.items() if key not in ("kind", "ids")}
        server.feed("POST", "items", {"items": [here]})
        server.feed("POST", "items", {"items": [dict(unplaced, collections=["Survival"])]})
        keys = server.keys()
        kept, gone = keys[here["id"]], keys[late["id"]]
        playlist, collection = make(server, "playlist", "Films", [gone]), make(server, "collection", "Mine", [gone])
        survival = titled(server, "/library/sections/1/collections", "Survival")
        held = entries(server, playlist)
        check("film: two rows, the unplaced one in the lists", kept != gone and [key for key, _ in held] == [gone]
              and members(server, collection) == [gone] and members(server, survival) == [gone], (keys, held))
        server.feed("POST", "items", {"items": [late]})
        check("film: placed, it is a version of the one here", server.keys() == {here["id"]: kept, late["id"]: kept}, server.keys())
        check("film: the playlist names that film, on the entry it had", entries(server, playlist) == [(kept, held[0][1])], entries(server, playlist))
        check("film: both collections hold it, tagged", members(server, collection) == [kept] and members(server, survival) == [kept]
              and count(server, collection) == 1 and tags(server, kept) == ["mine", "survival"],
              (members(server, collection), members(server, survival), count(server, collection), tags(server, kept)))
        server.feed("POST", "items", {"items": [dict(late, collections=[])]})
        check("film: the source takes back the collection it named, a person's stays",
              members(server, survival) == [] and members(server, collection) == [kept] and tags(server, kept) == ["mine"],
              (members(server, survival), members(server, collection), tags(server, kept)))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


def show(port):
    """Plex's own show for the Menendez story, re-placed as the Monster (2022) already here."""
    anthology = {"imdb": "tt13207736", "tmdb": 113988, "tvdb": 389492}
    work, server = E.start(port)
    try:
        E.push(server)
        other = dict(E.item(whole=True, **anthology), episode=3)
        other["id"] = other["path"] = E.ITEM["path"] + ".e03.mkv"
        other["file"] = "%s/%s" % (E.MOUNT, other["path"])
        server.feed("POST", "items", {"items": [other]})
        keys = server.keys()
        episode, sibling = server.row(keys[E.ITEM["id"]]), server.row(keys[other["id"]])
        left, there = episode["grandparentRatingKey"], sibling["grandparentRatingKey"]
        shows, seasons = make(server, "collection", "Shows", [left]), make(server, "collection", "Seasons", [episode["parentRatingKey"]])
        check("show: two shows, the first in a collection, its season in another", left != there and server.row(there)["guid"] == E.MONSTER
              and members(server, shows) == [left] and members(server, seasons) == [episode["parentRatingKey"]], (left, there))
        E.push(server, **anthology)
        moved = server.row(keys[E.ITEM["id"]])
        check("show: its one episode moves to the other show, and it goes",
              moved.get("grandparentRatingKey") == there and not server.row(left), moved.get("grandparentRatingKey"))
        check("show: the collection holds the show it is now, tagged", members(server, shows) == [there] and count(server, shows) == 1
              and tags(server, there) == ["shows"], (members(server, shows), count(server, shows), tags(server, there)))
        check("show: and its season's that season", members(server, seasons) == [moved["parentRatingKey"]], (members(server, seasons), moved["parentRatingKey"]))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


def agents(port):
    """A release placed as The Matrix by mistake, in the agent's collection and a person's playlist."""
    work = tempfile.mkdtemp(prefix="rex-foldlists-")
    V.catalog(work)
    cache = json.load(open(os.path.join(work, "plex_cache.json")))
    A.library(work)
    cache.update(json.load(open(os.path.join(work, "plex_cache.json"))))
    json.dump(cache, open(os.path.join(work, "plex_cache.json"), "w"))
    rows = json.load(open(os.path.join(work, "catalog.json")))
    here, late = V.item(0), V.item(1)
    matrix = rows["items"][0]
    matrix.update(_source="zurg", _sid=late["id"], _path=late["path"])
    matrix["Media"][0]["Part"][0]["file"] = late["file"]
    for field in ("viewCount", "viewOffset", "lastViewedAt", "userRating", "lastRatedAt"):
        matrix.pop(field, None)
    json.dump(rows, open(os.path.join(work, "catalog.json"), "w"))
    server = Server(work, port)
    try:
        server.feed("POST", "items", {"items": [here]})
        server.request("/library/sections/1/prefs?autoCollectionThreshold=2", "PUT")
        found = A.wait_for(server, 1)
        made = found[0]["ratingKey"] if found else None
        keys = server.keys()
        kept, wrong = keys[here["id"]], keys.get(late["id"])
        check("agent: The Matrix Collection holds the misplaced release", wrong == matrix["ratingKey"] and wrong in members(server, made),
              (keys, members(server, made)))
        playlist = make(server, "playlist", "Films", [wrong])
        # The film someone watched is the row that survives.
        server.request("/:/scrobble?key=%s&identifier=com.plexapp.plugins.library" % kept)
        status, body = server.feed("POST", "items", {"items": [late]})
        check("agent: placed right, it is a version of 127 Hours", server.keys().get(late["id"]) == kept, (body, server.keys()))
        check("agent: 127 Hours is not in The Matrix Collection", len(members(server, made)) == 2 and kept not in members(server, made)
              and tags(server, kept) == [], (members(server, made), tags(server, kept)))
        check("agent: the person's playlist names 127 Hours", [key for key, _ in entries(server, playlist)] == [kept], entries(server, playlist))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


def main():
    source = Bytes()
    for pushed in (*PARTS, WHOLE, *OTHERS, V.item(0), V.item(1), E.ITEM):
        source.files.add("/dav/" + pushed["path"])
    port = serve(source.handler())
    episodes(port)
    source_named(port)
    film(port)
    show(port)
    agents(port)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
