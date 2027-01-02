#!/usr/bin/env python3
"""Two releases of one title are one row with two Media, as a real PMS makes them.

The production rex listed 127 Hours twice on 2026-10-11: two releases in one zurg, each pushed
as its own item, identified to the same Plex guid, made two movies (407 movies and
~1,370 episodes doubled across the library). A real PMS's movie agent makes every file
of one title one item and offers them as versions. This drives the feed with zurg's
real entries for both releases (`fixtures/feed/duplicate_releases.json`), then starts
on the two rows the production rex actually held, which a restart must fold.

    python3 tests/test_feed_versions.py
"""
import json
import os
import shutil
import sys
import tempfile
import time
import urllib.parse

from test_feed import BYTES_TOKEN, BODY, MOUNT, LEGACY, Bytes, Events, Server, check, results, serve
from test_feed import item as feed_item
from test_feed import libraries, moved_to, register

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = json.load(open(os.path.join(HERE, "fixtures", "feed", "duplicate_releases.json")))
GUID = "plex://movie/5d77687d7e5fa10020bf080d"


def item(index, path=None):
    """zurg's entry, pushed as zurg pushes what DMM placed: a film, by its IMDb id and the TMDB id
    the fixture's answers name (44115)."""
    entry = FIXTURE["entries"][index]
    path = path or entry["path"]
    data = entry["entry"]
    return {"id": path, "path": path, "file": "%s/%s" % (MOUNT, path), "name": data["name"],
            "release": path.rsplit("/", 1)[0], "size": data["size"], "hash": data["hash"],
            "media_info": data["media_info"], "ids": {"imdb": data["imdb_id"], "tmdb": 44115}, "kind": "movie"}


def catalog(work, items=()):
    json.dump({"machineIdentifier": "00000000000000000000000000000000000000fd", "friendlyName": "rex-versions",
               "sections": LEGACY["sections"], "items": list(items)}, open(os.path.join(work, "catalog.json"), "w"))
    json.dump(FIXTURE["tmdb"], open(os.path.join(work, "tmdb_cache.json"), "w"))
    json.dump(FIXTURE["plex"], open(os.path.join(work, "plex_cache.json"), "w"))


def movies(server):
    return [row for row in server.rows("/library/sections/1/all?includeGuids=1") if row.get("guid") == GUID]


def files(row):
    return [part.get("file") for media in row.get("Media") or [] for part in media.get("Part") or []]


def read(server, row, file):
    """A part read of the Part reading `file`: the path the byte source was asked for."""
    source.seen.clear()
    part = [part for media in row.get("Media") or [] for part in media.get("Part") or [] if part.get("file") == file]
    if not part:
        return False, []
    status, raw = server.request(part[0]["key"], headers={"Range": "bytes=0-9"})
    hits = [seen[1] for seen in source.seen if seen[0] == "GET"]
    return status == 206 and raw == BODY[:10], hits[-1:]


source = Bytes()


def main():
    one, two = item(0), item(1)
    for pushed in (one, two):
        source.files.add("/dav/" + pushed["path"])
    handler = source.handler()

    def do_DELETE(self):
        # zurg's answer to a mount's WebDAV DELETE (`test_feed_delete.py`): 204.
        source.seen.append((self.command, urllib.parse.unquote(self.path), self.headers.get("Authorization"), None))
        self.reply(204)

    handler.do_DELETE = do_DELETE
    bytes_port = serve(handler)

    # -- live: the second release joins the first ------------------------------------
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        server.feed("POST", "items", {"items": [one]})
        key = server.keys().get(one["id"])
        server.request("/:/scrobble?key=%s&identifier=com.plexapp.plugins.library" % key)
        events = Events(server.port, server.token)
        mark = events.mark()
        status, body = server.feed("POST", "items", {"items": [two]})
        # Plex for Mac drew a release announced as a new row and then folded away in Recently
        # Added with the trash icon (the production server, 2026-10-13: The Darjeeling Limited).
        time.sleep(0.5)
        others = [(entry.get("itemID"), entry.get("state")) for name, frame in events.frames[mark:] if name == "timeline"
                  for entry in (frame.get("TimelineEntry") if isinstance(frame.get("TimelineEntry"), list)
                                else [frame.get("TimelineEntry")])
                  if entry and entry.get("itemID") != key and entry.get("state") in (0, 9)]
        check("the second release is never announced as a row of its own, created or deleted", others == [], others)
        listed = movies(server)
        row = server.row(key)
        check("the second release of a title is no new movie", status == 200 and body.get("created") == 0
              and [r.get("ratingKey") for r in listed] == [key], (body, [(r.get("ratingKey"), r.get("title")) for r in listed]))
        check("it is a second Media of the first release's row, as a real PMS's versions",
              files(row) == [one["file"], two["file"]] and row.get("viewCount") == 1, (files(row), row.get("viewCount")))
        check("the feed lists both ids on that one key", server.keys() == {one["id"]: key, two["id"]: key}, server.keys())
        for pushed in (one, two):
            ok, hit = read(server, row, pushed["file"])
            check("each version streams from its own release's path (%s)" % pushed["release"][:24],
                  ok and hit == ["/dav/" + pushed["path"]], (ok, hit))
        status, body = server.feed("POST", "items", {"items": [one, two]})
        check("both pushed again change nothing", body.get("unchanged") == 2 and body.get("created") == 0, body)

        moved = item(1, "movies/127 Hours moved/" + two["path"].rsplit("/", 1)[1])
        moved["id"] = two["id"]
        source.files.add("/dav/" + moved["path"])
        server.feed("POST", "items", {"items": [moved]})
        row = server.row(key)
        ok, hit = read(server, row, moved["file"])
        check("a moved second release moves its own Part, not the first's",
              files(row) == [one["file"], moved["file"]] and ok and hit == ["/dav/" + moved["path"]], (files(row), hit))

        status, body = server.feed("DELETE", "items", {"ids": [one["id"], one["id"]]})
        row = server.row(key)
        ok, hit = read(server, row, moved["file"])
        check("repeating one release id drops its Media once; the row stays, out of the trash",
              status == 200 and body.get("trashed") == 0 and files(row) == [moved["file"]] and not row.get("deletedAt")
              and server.keys() == {two["id"]: key} and body.get("deleted") == 1 and body.get("unknown") == 0,
              (body, files(row), row.get("deletedAt")))
        check("and the release left streams from its own path", ok and hit == ["/dav/" + moved["path"]], hit)
        status, body = server.feed("PUT", "snapshot", {"items": [moved]})
        check("a snapshot naming the release left removes nothing", status == 200 and server.keys() == {two["id"]: key},
              (status, body, server.keys()))
        server.feed("DELETE", "items", {"ids": [two["id"]]})
        check("removing the last release trashes the row as before", server.row(key).get("deletedAt"), server.row(key))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- a version its source now plays from another file ---------------------------------------
    # It takes that file's details on its own Media, also when the push that says so brings the
    # other release: the rebuild once ran after the two were one row and wrote one over the other.
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        quality = json.load(open(os.path.join(HERE, "fixtures", "feed", "quality_probes_0102.json")))

        def at(entry, name, probe):
            path = "%s/%s" % (entry["release"], name)
            return dict(entry, path=path, file="%s/%s" % (MOUNT, path), size=0, media_info=quality[probe])

        def told():
            return [(media.get("height"), media["Part"][0]["file"].rsplit("/", 1)[1]) for media in server.row(key)["Media"]]

        server.feed("POST", "items", {"items": [at(one, "a.m3u8", "hls1080")]})
        key = server.keys().get(one["id"])
        status, body = server.feed("POST", "items", {"items": [at(one, "a.mp4", "mp4360"), at(two, "b.m3u8", "hls720")]})
        check("a release's new file and a second release in one push are both on the row",
              server.keys() == {one["id"]: key, two["id"]: key} and told() == [(360, "a.mp4"), (720, "b.m3u8")], (body, told()))
        status, body = server.feed("POST", "items", {"items": [at(two, "b.mp4", "mp4360")]})
        check("the second release's new file changes its own Media alone", told() == [(360, "a.mp4"), (360, "b.mp4")], (body, told()))
        status, body = server.feed("POST", "items", {"items": [at(one, "a.mp4", "mp4360"), at(two, "b.mp4", "mp4360")]})
        check("the same again changes nothing", body.get("unchanged") == 2, body)
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- a version follows its folder to the library declared for it ---------------------------
    # A user's rex (#rex-support, 2026-11-05): zurg's `movies` and `movies_fhd` both fed Debrid
    # Movies, so a film's 2160p and 1080p releases became one row there. Once `movies_fhd` was
    # declared a library of its own (REX-1080p Movies), the row stayed whole in Debrid Movies
    # ("its releases sit in folders of different libraries"): its 1080p version listed there for
    # good and missing from the 1080p library.
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        # Each with a probe digest, as zurg pushes them: its snapshots name a probe by it alone.
        film, fhd = dict(one, probe="digest-of-one"), dict(moved_to(two, "movies_fhd"), probe="digest-of-fhd")
        source.files.add("/dav/" + fhd["path"])
        server.feed("POST", "items", {"items": [film, fhd]})
        key = server.keys().get(film["id"])
        server.request("/:/scrobble?key=%s&identifier=com.plexapp.plugins.library" % key)
        check("with nothing declared, a title's releases in two folders are one row in Movies",
              server.keys() == {film["id"]: key, fhd["id"]: key} and files(server.row(key)) == [film["file"], fhd["file"]],
              (server.keys(), files(server.row(key))))
        register(server, [{"name": "movies_fhd", "movies": "1080p Movies"}])
        fhd_library = int(libraries(server).get("1080p Movies", ("-1",))[0])
        status, body = server.feed("PUT", "snapshot", {"items": [dict(entry, media_info=None) for entry in (film, fhd)]})
        check("a snapshot naming both by their digests asks for the version that leaves, whole, and for no other",
              status == 200 and body.get("wants") == [fhd["id"]] and server.keys() == {film["id"]: key, fhd["id"]: key},
              (status, body, server.keys()))
        status, body = server.feed("POST", "items", {"items": [film, fhd]})
        keys = server.keys()
        row, split = server.row(key), server.row(keys.get(fhd["id"]))
        check("the next push takes the version in the declared folder out of the row, into that folder's library",
              status == 200 and keys.get(film["id"]) == key and keys.get(fhd["id"]) not in (None, key)
              and files(row) == [film["file"]] and row.get("librarySectionID") == 1
              and files(split) == [fhd["file"]] and split.get("librarySectionID") == fhd_library
              and split.get("guid") == GUID,
              (body, keys, files(row), row.get("librarySectionID"), files(split), split.get("librarySectionID"), split.get("guid")))
        check("the row someone watched keeps its key and its play", row.get("viewCount") == 1, row.get("viewCount"))
        ok, hit = read(server, split, fhd["file"])
        check("the version that left streams from its own path", ok and hit == ["/dav/" + fhd["path"]], hit)
        status, body = server.feed("POST", "items", {"items": [film, fhd]})
        check("pushed again, both stay where they are", body.get("unchanged") == 2 and server.keys() == keys, (body, server.keys()))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- two sources, one mount: the same file from each ---------------------------------------
    # Two zurgs left on zurg's default mount_path push the same release under the same `file`.
    # The second one's item was dropped as "a file another row already reads", and the row went
    # to the trash when the first source let the release go while the second still had it.
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        server.request("/rex/sources/tb", "PUT", {"url": "http://127.0.0.1:%d/dav" % bytes_port,
                                                  "bearer": BYTES_TOKEN, "mount": MOUNT},
                       {"Content-Type": "application/json"})
        listed = lambda name: {row["id"]: row["ratingKey"]
                               for row in (server.feed("GET", "items", source=name)[1] or {}).get("items", [])}
        server.feed("POST", "items", {"items": [one]})
        status, body = server.feed("POST", "items", {"items": [one]}, source="tb")
        check("the second source's copy of a file is a release of its own there",
              status == 200 and one["id"] in listed("tb"), (body, listed("tb")))
        server.feed("DELETE", "items", {"ids": [one["id"]]})
        key = listed("tb").get(one["id"])
        row = server.row(key) if key else {}
        ok, hit = read(server, row, one["file"]) if key else (False, [])
        check("the first source letting it go leaves the second source's row out of the trash",
              key and not row.get("deletedAt") and ok, (key, row.get("deletedAt"), hit))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- one title from both sources, then the second source pushes the first's file ----------
    # The row held a release of tb's (its second), so the first release's file read as tb's own
    # and tb's copy of it was dropped.
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        server.request("/rex/sources/tb", "PUT", {"url": "http://127.0.0.1:%d/dav" % bytes_port,
                                                  "bearer": BYTES_TOKEN, "mount": MOUNT},
                       {"Content-Type": "application/json"})
        listed = lambda name: {row["id"]: row["ratingKey"]
                               for row in (server.feed("GET", "items", source=name)[1] or {}).get("items", [])}
        server.feed("POST", "items", {"items": [one]})
        server.feed("POST", "items", {"items": [two]}, source="tb")
        status, body = server.feed("POST", "items", {"items": [one]}, source="tb")
        check("a file one source's release reads is another source's to push, on a row both hold",
              one["id"] in listed("tb") and two["id"] in listed("tb"), (body, listed("tb"), listed("zurg")))
        # Deleted, the file goes at every source whose release reads it: deleted at the first alone,
        # the other pushed it back with its next snapshot.
        source.seen.clear()
        key = listed("tb").get(one["id"])
        status = server.request("/library/metadata/%s" % key, "DELETE")[0]
        deletes = [seen[1] for seen in source.seen if seen[0] == "DELETE" and seen[1] == "/dav/" + one["path"]]
        check("a delete removes a shared file at each source holding it", status == 200 and len(deletes) == 2,
              (status, deletes, source.seen))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- a theme track's key is never a pushed row's -------------------------------------------
    # `/theme/{v}/metadata` mints a track row; its key was the highest row key plus one, and the
    # feed's next row took the same one.
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        server.feed("POST", "items", {"items": [one]})
        film = server.keys().get(one["id"])
        track = ((server.request("/library/metadata/%s/theme/1/metadata" % film)[1] or {}).get("MediaContainer", {})
                 .get("Metadata") or [{}])[0].get("ratingKey")
        new = feed_item("new")
        source.files.add("/dav/" + new["path"])
        server.feed("POST", "items", {"items": [new]})
        pushed = server.keys().get(new["id"])
        check("a row pushed after a theme track is minted takes another key",
              track and pushed and str(track) != str(pushed) and server.row(str(track)).get("type") == "track",
              (track, pushed, server.row(str(track)).get("type")))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- a file name is no header ------------------------------------------------------------
    # A download names the attachment after the media file, as a source pushed it: a line
    # break in that name wrote a header of its own (`Set-Cookie`) into the answer.
    work = tempfile.mkdtemp(prefix="rex-versions-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        crafted = item(0, "movies/127 Hours/a\r\nSet-Cookie: injected=1.mkv")
        source.files.add("/dav/" + crafted["path"])
        status, body = server.feed("POST", "items", {"items": [crafted]})
        key = server.keys().get(crafted["id"])
        parts = [part for media in (server.row(key).get("Media") or []) for part in media.get("Part") or []] if key else []
        if parts:
            import socket
            sock = socket.create_connection(("127.0.0.1", server.port), timeout=10)
            sock.sendall(("HEAD %s?download=1&X-Plex-Token=%s HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                          % (parts[0]["key"], server.token)).encode())
            head = b""
            while b"\r\n\r\n" not in head:
                piece = sock.recv(4096)
                if not piece:
                    break
                head += piece
            sock.close()
            lines = head.decode("latin-1").split("\r\n\r\n")[0].split("\r\n")
            check("a file name with a line break writes no header of its own",
                  not any(line.lower().startswith("set-cookie: injected") for line in lines), lines)
        else:
            check("the crafted release is pushed", False, (status, body, key))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- restart: the two rows the production rex held are folded ----------------------------
    work = tempfile.mkdtemp(prefix="rex-versions-")
    # They were the production rex's `rd` source's; the test's source is `zurg`.
    catalog(work, [dict(row, _source="zurg") for row in FIXTURE["rows"]])
    server = Server(work, bytes_port)
    try:
        old = [row["ratingKey"] for row in FIXTURE["rows"]]
        listed = movies(server)
        row = server.row(old[0])
        check("the production rex's two 127 Hours rows start as one movie on the older key",
              [r.get("ratingKey") for r in listed] == [old[0]] and len(row.get("Media") or []) == 2
              and server.request("/library/metadata/%s" % old[1])[0] == 404,
              ([(r.get("ratingKey"), len(r.get("Media") or [])) for r in listed], old))
        check("the feed finds both of its releases on that key",
              server.keys() == {r["_sid"]: old[0] for r in FIXTURE["rows"]}, server.keys())
        status, body = server.feed("POST", "items", {"items": [one, two]})
        check("their next push is that row, not two new ones", body.get("created") == 0 and len(movies(server)) == 1,
              (body, len(movies(server))))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    # -- a save cut short: the survivor written, the absorbed row not yet deleted ------
    work = tempfile.mkdtemp(prefix="rex-versions-")
    survivor, absorbed = [dict(row, _source="zurg") for row in FIXTURE["rows"]]
    tag = lambda row: dict(row["Media"][0], _source="zurg", _sid=row["_sid"], _path=row["_path"])
    catalog(work, [dict(survivor, Media=[tag(survivor), tag(absorbed)]), absorbed])
    server = Server(work, bytes_port)
    try:
        row = server.row(survivor["ratingKey"])
        check("an absorbed row back after a cut-short save folds without a second copy of its Media",
              len(movies(server)) == 1 and files(row) == [m["Part"][0]["file"] for m in (survivor["Media"][0], absorbed["Media"][0])],
              files(row))
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
