#!/usr/bin/env python3
"""A show's seasons and episodes name it by its own slug, the one Plex's agent gives it (rex#36).

53b4392c gave a film and a show the agent's `slug` instead of one made of the title, which Plex for
Apple TV looks a title's cast up by. A season's `parentSlug` and an episode's `grandparentSlug`
were still made of the show's TITLE when the rows were built (`hierarchy::fill_real`), so a show
whose agent slug is not its slugified title disagreed with its own seasons and episodes, and a
Fix Match or a refresh that changed the show's slug never reached them. A real PMS names them by
the show's slug (plexlab's Firefly in `fixtures/agent_description_s1434.json`: `slug`,
`parentSlug` and `grandparentSlug` all `firefly`).

Plex's agent answers from recordings: Detective Conan, whose agent slug is `case-closed`, from
`fixtures/feed/blank_tiles.json` (its title search, its seasons and season 1's episodes, recorded
from metadata.provider.plex.tv on 2026-10-17); Firefly, slug `firefly`, from
`fixtures/feed/specials.json`. The stub answers rex's own requests with those rows: the lookup by
TMDB id and the Fix Match search by title are asked with keys the recordings were not taken
under, and are answered with the same recorded show rows.

  (a) a Conan episode its source placed (TMDB 30983, S1E1): the show is `case-closed`, and so are
      its season's `parentSlug` and its episode's `grandparentSlug`, on their detail, in the
      show's children and allLeaves and the season's children;
  (b) rows an older rex built from the title (`detective-conan` on the show, the season and the
      episode): a refresh of the show gives the show and both children `case-closed`;
  (c) the Conan show Fix Matched to Firefly: the show and its children name `firefly`;
  (d) a refresh that finds the agent renamed the slug (`fixtures/feed/slug_agent_rows.json`
      `renamed`), then a Fix Match to the same show from the search answer kept from before: the
      newer slug stays, on the show and its children;
  (e) the show Fix Matched to a title the agent gives no slug (`unslugged`): the show and its
      children carry none, not the one they had.

    python3 tests/test_show_slug_children.py
"""
import http.server
import json
import os
import shutil
import sqlite3
import sys
import tempfile
import threading
import time
import urllib.parse

from test_feed import ENTRIES, LEGACY, MOUNT, Bytes, Server, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
TILES = json.load(open(os.path.join(HERE, "fixtures", "feed", "blank_tiles.json")))
SPECIALS = json.load(open(os.path.join(HERE, "fixtures", "feed", "specials.json")))
CONAN = "plex://show/5d9c0847705e7a001e6d7c86"
FIREFLY = "plex://show/5d9c086c7d06d9001ffd27aa"
CONAN_MATCH = next(value for key, value in TILES["plex"].items() if key.startswith("POST") and "Conan" in key)
FIREFLY_MATCH = SPECIALS["plex"]['POST /library/metadata/matches {"guid": "tmdb://1437", "type": 2}']
DERIVED = json.load(open(os.path.join(HERE, "fixtures", "feed", "slug_agent_rows.json")))
RECORDED = {key.split(" ")[1]: value for key, value in list(TILES["plex"].items()) + list(SPECIALS["plex"].items())
            if key.startswith("GET ")}
PATH = "shows/Detective.Conan.S01.1080p/Detective.Conan.S01E01.1080p.mkv"
EPISODE = {"id": PATH, "path": PATH, "file": "%s/%s" % (MOUNT, PATH), "name": "Detective.Conan.S01E01.1080p",
           "release": "shows/Detective.Conan.S01.1080p", "size": 1 << 30, "hash": "c0a2" * 10,
           "ids": {"tmdb": 30983}, "kind": "episode", "season": 1, "episode": 1,
           "media_info": ENTRIES["episode"]["entry"]["media_info"]}


class Agent(http.server.ThreadingHTTPServer):
    daemon_threads = True
    # Rows the agent answers its item GET with instead of the recorded ones, by ratingKey (leg d),
    # and whether its Firefly is the one with no slug (leg e).
    items = {}
    unslugged = False


class Handler(http.server.BaseHTTPRequestHandler):
    def answer(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        try:
            body = json.loads(raw or b"{}")
        except ValueError:
            body = {}
        path = urllib.parse.urlsplit(self.path).path
        found = {"MediaContainer": {"size": 0}}
        prefix = "/metadata.provider.plex.tv"
        if path.startswith(prefix + "/library/metadata/"):
            tail = path[len(prefix):]
            if self.command == "POST" and tail == "/library/metadata/matches":
                if body.get("guid") == "tmdb://30983" or "conan" in str(body.get("title", "")).lower():
                    found = CONAN_MATCH
                elif body.get("guid") == "tmdb://1437" or str(body.get("title", "")).lower() == "firefly":
                    found = FIREFLY_MATCH
                    if self.server.unslugged:
                        found = {"MediaContainer": dict(FIREFLY_MATCH["MediaContainer"], Metadata=[DERIVED["unslugged"]])}
            elif tail in RECORDED:
                found = RECORDED[tail]
            elif tail.count("/") == 3:  # GET /library/metadata/<id>: the show's own row, a refresh's read
                item = tail.rsplit("/", 1)[1]
                if item in self.server.items:
                    found = {"MediaContainer": {"size": 1, "Metadata": [self.server.items[item]]}}
                for match in (CONAN_MATCH, FIREFLY_MATCH):
                    for row in match["MediaContainer"].get("Metadata") or []:
                        if row.get("ratingKey") == item and item not in self.server.items:
                            found = {"MediaContainer": {"size": 1, "Metadata": [row]}}
        out = json.dumps(found).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    do_GET = do_POST = do_PUT = do_DELETE = answer

    def log_message(self, *args):
        pass


def slugs(server, show):
    """(show slug, every season parentSlug, every episode grandparentSlug) as each listing projects them."""
    seasons = server.rows("/library/metadata/%s/children" % show)
    leaves = server.rows("/library/metadata/%s/allLeaves" % show)
    out = {"show": {server.row(show).get("slug")}, "season": set(), "episode": set()}
    for season in seasons:
        out["season"].add(season.get("parentSlug"))
        out["season"].add(server.row(season["ratingKey"]).get("parentSlug"))
        for episode in server.rows("/library/metadata/%s/children" % season["ratingKey"]):
            out["episode"].add(episode.get("grandparentSlug"))
    for episode in leaves:
        out["episode"].add(episode.get("grandparentSlug"))
        out["episode"].add(server.row(episode["ratingKey"]).get("grandparentSlug"))
    return out


def everywhere(slug):
    return {"show": {slug}, "season": {slug}, "episode": {slug}}


def wait(test, seconds=15):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if test():
            return True
        time.sleep(0.25)
    return test()


def fresh(work):
    os.makedirs(work)
    json.dump({"machineIdentifier": "00000000000000000000000000000000000000c6", "friendlyName": "rex-slugs",
               "sections": LEGACY["sections"], "items": []}, open(os.path.join(work, "catalog.json"), "w"))


def main():
    agent = Agent(("127.0.0.1", 0), Handler)
    threading.Thread(target=agent.serve_forever, daemon=True).start()
    keys = {"REX_PLEXTV_URL": "http://127.0.0.1:%d" % agent.server_address[1]}
    bytes_port = serve(Bytes().handler())
    root = tempfile.mkdtemp(prefix="rex-slugs-")
    try:
        # -- (a) ------------------------------------------------------------------------------
        work = os.path.join(root, "pushed")
        fresh(work)
        server = Server(work, bytes_port, keys=keys)
        try:
            status, body = server.feed("POST", "items", {"items": [EPISODE]})
            episode = server.keys().get(PATH)
            show = server.row(episode).get("grandparentRatingKey") if episode else None
            check("(a) the placed Conan episode is taken under Plex's Detective Conan",
                  status == 200 and show and server.row(show).get("guid") == CONAN, (status, body, show and server.row(show).get("guid")))
            got = slugs(server, show) if show else {}
            check("(a) the show is the agent's case-closed, and so are its seasons' parentSlug and episodes' grandparentSlug",
                  got == everywhere("case-closed"), got)
        finally:
            server.stop()

        # -- (b) ------------------------------------------------------------------------------
        # The same rows as an older rex wrote them, every slug made of the title, in the state file.
        with sqlite3.connect(os.path.join(work, "rex.db")) as db:
            for kind, field in (("show", "slug"), ("season", "parentSlug"), ("episode", "grandparentSlug")):
                db.execute("UPDATE row SET body = json_set(body, '$.%s', 'detective-conan') "
                           "WHERE json_valid(body) AND json_extract(body, '$.type') = ?" % field, (kind,))
            changed = db.execute("SELECT count(*) FROM row WHERE json_valid(body) AND "
                                 "(json_extract(body, '$.slug') = 'detective-conan' OR json_extract(body, '$.parentSlug') = "
                                 "'detective-conan' OR json_extract(body, '$.grandparentSlug') = 'detective-conan')").fetchone()[0]
        check("(b) the state file holds the show, its season and its episode with title-made slugs", changed >= 3, changed)
        server = Server(work, bytes_port, keys=keys)
        try:
            older = slugs(server, show)
            check("(b) after a start the show is still held with its older, title-made slug", older["show"] == {"detective-conan"}, older)
            server.request("/library/metadata/%s/refresh" % show, "PUT")
            check("(b) a refresh of the show gives it the agent's case-closed, and its seasons and episodes too",
                  wait(lambda: slugs(server, show) == everywhere("case-closed")), slugs(server, show))
        finally:
            server.stop()

        # -- (c) ------------------------------------------------------------------------------
        matched = os.path.join(root, "matched")
        fresh(matched)
        server = Server(matched, bytes_port, keys=keys)
        try:
            server.feed("POST", "items", {"items": [EPISODE]})
            episode = server.keys().get(PATH)
            show = server.row(episode).get("grandparentRatingKey")
            status, body = server.request("/library/metadata/%s/matches?manual=1&title=Firefly&year=2002" % show)
            found = ((body or {}).get("MediaContainer") or {}).get("SearchResult") or [] if status == 200 else []
            candidate = next((row for row in found if row.get("guid") == FIREFLY), {})
            status, _ = server.request("/library/metadata/%s/match?guid=%s&name=%s&year=2002"
                                       % (show, urllib.parse.quote(FIREFLY, safe=""), urllib.parse.quote("Firefly")), "PUT")
            check("(c) the Conan show is Fix Matched to Firefly", status == 200 and candidate
                  and server.row(show).get("guid") == FIREFLY, (status, [row.get("guid") for row in found], server.row(show).get("guid")))
            got = slugs(server, show)
            check("(c) the show and its seasons and episodes name the picked show's slug, firefly", got == everywhere("firefly"), got)
        finally:
            server.stop()

        # -- (d) ------------------------------------------------------------------------------
        renamed = os.path.join(root, "renamed")
        fresh(renamed)
        server = Server(renamed, bytes_port, keys=keys)
        try:
            server.feed("POST", "items", {"items": [EPISODE]})
            episode = server.keys().get(PATH)
            show = server.row(episode).get("grandparentRatingKey")
            # The search answer Fix Match offers, kept from before the agent renamed the slug.
            status, body = server.request("/library/metadata/%s/matches?manual=1&title=%s&year=1996" % (show, urllib.parse.quote("Detective Conan")))
            found = ((body or {}).get("MediaContainer") or {}).get("SearchResult") or [] if status == 200 else []
            Agent.items = {CONAN.rsplit("/", 1)[1]: DERIVED["renamed"]}
            server.request("/library/metadata/%s/refresh" % show, "PUT")
            check("(d) a refresh takes the agent's renamed slug for the show and its children",
                  wait(lambda: slugs(server, show) == everywhere("detective-conan-1996")), slugs(server, show))
            status, _ = server.request("/library/metadata/%s/match?guid=%s&name=%s&year=1996"
                                       % (show, urllib.parse.quote(CONAN, safe=""), urllib.parse.quote("Detective Conan")), "PUT")
            check("(d) Fix Matched again from the search answer kept from before, it keeps the newer slug",
                  status == 200 and any(row.get("guid") == CONAN for row in found) and slugs(server, show) == everywhere("detective-conan-1996"),
                  (status, slugs(server, show)))
        finally:
            Agent.items = {}
            server.stop()

        # -- (e) ------------------------------------------------------------------------------
        bare = os.path.join(root, "unslugged")
        fresh(bare)
        server = Server(bare, bytes_port, keys=keys)
        try:
            server.feed("POST", "items", {"items": [EPISODE]})
            episode = server.keys().get(PATH)
            show = server.row(episode).get("grandparentRatingKey")
            Agent.unslugged = True
            server.request("/library/metadata/%s/matches?manual=1&title=Firefly&year=2002" % show)
            status, _ = server.request("/library/metadata/%s/match?guid=%s&name=%s&year=2002"
                                       % (show, urllib.parse.quote(FIREFLY, safe=""), urllib.parse.quote("Firefly")), "PUT")
            got = slugs(server, show)
            check("(e) Fix Matched to a title the agent gives no slug, the show and its children carry none",
                  status == 200 and server.row(show).get("guid") == FIREFLY and got == {"show": {None}, "season": {None}, "episode": {None}}, (status, got))
        finally:
            Agent.unslugged = False
            server.stop()
    finally:
        shutil.rmtree(root, ignore_errors=True)
        agent.shutdown()
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
