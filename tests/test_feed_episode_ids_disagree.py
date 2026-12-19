#!/usr/bin/env python3
"""An episode placed by ids Plex's agent splits between two of its episodes is the one listing more of them.

On fun's rex (2026-12-19) three QI files sat one episode off: "VG (Part 1)" on S10E17 "Jolly", "Jolly"
on S10E16 "VG Part Two" and "Monster Mash" on S13E12 "Medieval and Macabre". zurg placed each by DMM's
answer, TMDB's numbers and episode id with TVDB's episode id, and TMDB and TVDB agree on every pair by
title and air date. Plex's agent does not: its S10E15-E17 list the TVDB ids of TVDB's S10E16, S10E17
and S10E15, and its S13E12/E13 each other's. rex took the first of Plex's episodes listing any id the
file was placed by, so VG Part One, TVDB's 4459923, went to Plex's "Jolly", which lists that TVDB id
beside Jolly's own TMDB id.

Plex's episode for a placed file is the one listing the most of its ids less those it contradicts (an
id of the same kind that is another), the pushed numbers breaking a tie; a row whose ids say as much
against the file as for it is not its episode, and moves on its key.

`fixtures/feed/qi_rotated_tvdb_1219.json` holds fun's rows, zurg's items for the three files and the
Plex agent's answers rex asked for, recorded once.

    python3 tests/test_feed_episode_ids_disagree.py
"""
import json
import os
import shutil
import sys
import tempfile

from test_feed import LEGACY, MOUNT, Bytes, Server, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = json.load(open(os.path.join(HERE, "fixtures", "feed", "qi_rotated_tvdb_1219.json")))
ITEMS = FIXTURE["items"]


def rows():
    out = []
    for row in FIXTURE["rows"].values():
        row = json.loads(json.dumps(row))
        for holder in [row] + list(row.get("Media") or []):
            if holder.get("_source"):
                holder["_source"] = "zurg"
        for media in row.get("Media") or []:
            for part in media.get("Part") or []:
                part["file"] = "%s/%s" % (MOUNT, media.get("_sid") or row.get("_sid"))
                if part.get("_source"):
                    part["_source"] = "zurg"
        out.append(row)
    return out


def pushed(item):
    return {key: value for key, value in dict(item, file="%s/%s" % (MOUNT, item["path"])).items() if key != "row"}


def where(server, item):
    """The row holding the item's file: its key, season, index and the TMDB episode its Guids name."""
    key = server.keys().get(item["id"])
    row = server.row(key)
    tmdb = [int(guid["id"][7:]) for guid in row.get("Guid") or [] if guid.get("id", "").startswith("tmdb://")]
    return key, row.get("parentIndex"), row.get("index"), tmdb, row.get("title")


def main(keys=None):
    source = Bytes()
    for row in rows():
        for media in row.get("Media") or []:
            source.files.add("/dav/" + (media.get("_sid") or row.get("_sid")))
    bytes_port = serve(source.handler())
    work = tempfile.mkdtemp(prefix="rex-idsdisagree-")
    json.dump({"machineIdentifier": "00000000000000000000000000000000000000e9", "friendlyName": "rex-idsdisagree",
               "sections": LEGACY["sections"], "items": rows()}, open(os.path.join(work, "catalog.json"), "w"))
    json.dump(FIXTURE["plex"], open(os.path.join(work, "plex_cache.json"), "w"))
    server = Server(work, bytes_port, keys=keys)
    try:
        before = {item["path"].rsplit("/", 1)[-1]: where(server, item) for item in ITEMS}
        check("fun's VG (Part 1) file sits on Plex's S10E17 Jolly", before["QI - s10e16 - VG (Part 1).mkv"][2] == 17, before)
        status, body = server.feed("POST", "items", {"items": [pushed(item) for item in ITEMS]})
        check("pushed as zurg places them, by digest: taken",
              status == 200 and not body.get("rejected") and not body.get("wants"), body)
        placed = {item["path"].rsplit("/", 1)[-1]: (item, where(server, item)) for item in ITEMS}
        wrong = {name: got for name, (item, got) in placed.items()
                 if (got[1], got[2]) != (item["season"], item["episode"]) or got[3] != [item["tmdb_episode"]]}
        check("each file is on Plex's episode listing its TMDB id at its numbers, not the one listing only its TVDB id",
              not wrong, wrong)
        kept = [name for name, (item, got) in placed.items() if got[0] != item["row"]]
        check("each row is re-identified on its own key", not kept, kept)
        status, body = server.feed("POST", "items", {"items": [pushed(item) for item in ITEMS]})
        check("pushed again, nothing changes",
              status == 200 and body.get("unchanged") == len(ITEMS) and not body.get("updated"), body)
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
