#!/usr/bin/env python3
"""Two rows a source's correction makes one keep what each account did on either of them.

rex folds the rows a corrected push shows to be one title (`feed::fold_versions`): the second file of a
user's two-part My Name Is Earl S3E6 (`test_feed_fold_lists.py`), a release placed at last as a film
already here. The row the OWNER watched survives, and only its own state: what any other account had
watched, rated or started on the absorbed row went with it, as did the owner's own where both rows
held some. rex writes one title's watch state to all
its rows (`update_view`), and these are one title. The survivor takes it now:

* an account's play, rating and resume point, whoever it is, kept to that account;
* a rating on one row and a play on the other, both; of two resume points the later;
* a resume point in a second part, counted from the start of the first;
* a play in the history names the survivor, where it named a row that answers 404;
* a rating on a show that goes, its last episode re-placed under the show it is (Monster);
* all of it across a restart.

plex.tv is a stub listing plexlab's shared user (`test_watch_import.py`'s share of every library).

    python3 tests/test_feed_fold_watch.py
"""
import http.server
import json
import os
import shutil
import sys
import tempfile
import time
import threading
import urllib.request

import test_accounts as A
import test_feed_episode_other_show as E
import test_feed_fold_lists as L
import test_feed_versions as V
import test_watch_import as W
from test_feed import BYTES_TOKEN, MOUNT, Bytes, check, results, serve

OWNER, SHARED = A.OWNER, A.SHARED
LIBRARY = ("identifier", "com.plexapp.plugins.library")


def feed(server, method, leaf, body):
    request = urllib.request.Request("http://127.0.0.1:%d/rex/%s" % (server.port, leaf), method=method,
                                     data=json.dumps(body).encode() if body is not None else None,
                                     headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.loads(response.read() or b"{}")


def keys(server):
    return {row["id"]: row["ratingKey"] for row in feed(server, "GET", "feed/zurg/items", None)["items"]}


def row(server, who, key):
    return A.rex_rows(server.ask(who, "GET", "/library/metadata/" + key)[1]).get(key, {})


def state(server, who, key):
    held = row(server, who, key)
    return held.get("viewCount"), held.get("userRating"), held.get("viewOffset")


def history(server):
    body = server.ask(OWNER, "GET", "/status/sessions/history/all", [("type", "0,1")])[1] or {}
    return sorted((str(entry["accountID"]), str(entry.get("ratingKey")), entry.get("key"))
                  for entry in body.get("MediaContainer", {}).get("Metadata", []))


def show(port):
    """The Menendez story's own show in Plex, rated, its one episode re-placed as Monster (2022)'s."""
    anthology = {"imdb": "tt13207736", "tmdb": 113988, "tvdb": 389492}
    work, server = E.start(port)
    try:
        E.push(server)
        other = dict(E.item(whole=True, **anthology), episode=3)
        other["id"] = other["path"] = E.ITEM["path"] + ".e03.mkv"
        other["file"] = "%s/%s" % (E.MOUNT, other["path"])
        server.feed("POST", "items", {"items": [other]})
        held = server.keys()
        left, there = (server.row(held[one["id"]])["grandparentRatingKey"] for one in (E.ITEM, other))
        server.request("/:/rate?key=%s&identifier=com.plexapp.plugins.library&rating=8" % left, method="PUT")
        check("show: two shows, the first rated", left != there and server.row(left).get("userRating") == 8
              and server.row(there).get("userRating") is None, (left, there, server.row(left).get("userRating")))
        E.push(server, **anthology)
        check("show: its episode moved and it went, its rating on the show it is now", not server.row(left)
              and server.row(there).get("userRating") == 8, server.row(there).get("userRating"))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)


def main():
    source = Bytes()
    here, late = V.item(0), V.item(1)
    for pushed in (*L.PARTS, here, late, E.ITEM):
        source.files.add("/dav/" + pushed["path"])
    port = serve(source.handler())
    show(port)
    A.PlexTv.tokens = W.LIST
    stub = http.server.ThreadingHTTPServer(("127.0.0.1", A.free_port()), A.PlexTv)
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    work = tempfile.mkdtemp(prefix="rex-foldwatch-")
    V.catalog(work)
    path = os.path.join(work, "catalog.json")
    document = json.load(open(path))
    document["machineIdentifier"] = A.MACHINE
    json.dump(document, open(path, "w"))
    json.dump({"machine": A.MACHINE, "token": A.SERVER_TOKEN, "owner": "owner", "email": "owner@example.com",
               "feature_uuids": [], "account_id": 316687974, "view_state_cursor": None, "access_tokens": []},
              open(os.path.join(work, "claim_state.json"), "w"))
    server = A.Server(work, stub.server_address[1])
    try:
        feed(server, "PUT", "sources/zurg", {"url": "http://127.0.0.1:%d/dav" % port, "bearer": BYTES_TOKEN, "mount": MOUNT})
        unplaced = {key: value for key, value in late.items() if key not in ("kind", "ids")}
        for pushed in (*L.UNNUMBERED, here, unplaced):
            feed(server, "POST", "feed/zurg/items", {"items": [pushed]})
        now = keys(server)
        episode, second = (now[part["id"]] for part in L.PARTS)
        film, other = now[here["id"]], now[late["id"]]
        check("before: two rows of the episode and two of the film", len({episode, second, film, other}) == 4, now)

        # Both rows started: the one watched last is the point to resume at.
        server.ask(SHARED, "GET", "/:/progress", [("key", film), ("time", "600000"), ("state", "stopped"), LIBRARY])
        time.sleep(1.1)
        # The shared user watched and rated the episode's first part, and is halfway into the second
        # film row. The owner is two minutes into the episode's second part, which makes that row the
        # survivor, and rated the first film row and watched the second.
        for who, method, path, query in (
                (SHARED, "GET", "/:/scrobble", [("key", episode)]), (SHARED, "PUT", "/:/rate", [("key", episode), ("rating", "8")]),
                (SHARED, "GET", "/:/progress", [("key", other), ("time", "2400000"), ("state", "stopped")]),
                (OWNER, "GET", "/:/progress", [("key", second), ("time", "120000"), ("state", "stopped")]),
                (OWNER, "PUT", "/:/rate", [("key", film), ("rating", "6")]), (OWNER, "GET", "/:/scrobble", [("key", other)])):
            status, _ = server.ask(who, method, path, query + [LIBRARY])
            check("before: %s %s is taken" % (method, path), status == 200, status)
        length = row(server, OWNER, episode)["Media"][0]["Part"][0]["duration"]
        wanted = {"the shared user's episode": (SHARED, episode, (1, 8, None)), "the owner's episode": (OWNER, episode, (None, None, 120000 + length)),
                  "the shared user's film": (SHARED, film, (None, None, 2400000)), "the owner's film": (OWNER, film, (1, 6, None))}
        check("before: each account's state is on the row it used", state(server, SHARED, episode) == (1, 8, None)
              and state(server, SHARED, other) == (None, None, 2400000) and state(server, OWNER, film) == (None, 6, None)
              and state(server, OWNER, other) == (1, None, None),
              [state(server, who, key) for who in (SHARED, OWNER) for key in (episode, second, film, other)])
        plays = history(server)
        check("before: the history holds both accounts' plays", len(plays) == 2 and {play[1] for play in plays} == {episode, other}, plays)
        hub = A.rex_rows(server.ask(SHARED, "GET", "/hubs/home/continueWatching")[1])
        check("before: the shared user's Continue Watching holds the film's second row", other in hub, sorted(hub))

        feed(server, "POST", "feed/zurg/items", {"items": [*L.PARTS, late]})
        now = keys(server)
        # The row the owner watched survives, on its key.
        gone = {second: now[L.PARTS[1]["id"]], episode: now[L.PARTS[0]["id"]], other: now[late["id"]], film: now[here["id"]]}
        check("the correction leaves one row of each", gone[second] == gone[episode] and gone[film] == gone[other]
              and len(row(server, OWNER, gone[second])["Media"][0]["Part"]) == 2, now)
        wanted = {name: (who, gone[key], want) for name, (who, key, want) in wanted.items()}

        def holds(label):
            for name, (who, key, want) in wanted.items():
                check("%s: %s" % (label, name), state(server, who, key) == want, (state(server, who, key), want))
            want = sorted((account, gone[key], "/library/metadata/" + gone[key]) for account, key, _ in plays)
            check("%s: every play in the history names a row that is there" % label, plays and history(server) == want, (history(server), want))
            hub = A.rex_rows(server.ask(SHARED, "GET", "/hubs/home/continueWatching")[1])
            check("%s: the shared user's Continue Watching holds the film" % label, gone[film] in hub, sorted(hub))

        holds("folded")
        server.stop()
        server = A.Server(work, stub.server_address[1])
        holds("after a restart")
    finally:
        server.stop()
        stub.shutdown()
        shutil.rmtree(work, ignore_errors=True)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
