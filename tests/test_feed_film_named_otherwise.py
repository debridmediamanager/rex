#!/usr/bin/env python3
"""A film titled by ids its source no longer places it by is named again by the ones it does.

On fun's rex (2026-12-19) GJ.Y's "Sibling's Bond Arc" recap sat titled Demon Slayer: Kimetsu no
Yaiba Mt. Natagumo Arc (2020), its `_identify` naming tt14888874, while zurg placed it as Sibling's
Bond (tt14888860, TMDB 820232) and the row's own `_ids` said so. A push had written the new ids on
the row without naming it by them, and every push since compared its ids with the row's, found them
alike and asked nothing. Heroes Rising stayed My Hero Academia: Two Heroes the same way.

A film named by its source's placement whose ids are not the push's is named again by the push's.

`fixtures/feed/film_named_otherwise_1219.json` holds fun's row, zurg's item for its file and the Plex
agent's answers for both films, recorded once.

    python3 tests/test_feed_film_named_otherwise.py
"""
import json
import os
import shutil
import sys
import tempfile

from test_feed import LEGACY, MOUNT, Bytes, Server, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = json.load(open(os.path.join(HERE, "fixtures", "feed", "film_named_otherwise_1219.json")))
[ITEM] = FIXTURE["items"]
SIBLINGS_BOND = "plex://movie/607daa5192112d00351a1bc7"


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


def main(keys=None):
    source = Bytes()
    for row in rows():
        source.files.add("/dav/" + row.get("_sid"))
    bytes_port = serve(source.handler())
    work = tempfile.mkdtemp(prefix="rex-namedotherwise-")
    json.dump({"machineIdentifier": "00000000000000000000000000000000000000ea", "friendlyName": "rex-namedotherwise",
               "sections": LEGACY["sections"], "items": rows()}, open(os.path.join(work, "catalog.json"), "w"))
    json.dump(FIXTURE["plex"], open(os.path.join(work, "plex_cache.json"), "w"))
    server = Server(work, bytes_port, keys=keys)
    try:
        key = ITEM["row"]
        before = server.row(key)
        check("fun's row is titled Mt. Natagumo Arc", before.get("title", "").endswith("Mt. Natagumo Arc"), before.get("title"))
        pushed = {k: v for k, v in dict(ITEM, file="%s/%s" % (MOUNT, ITEM["path"])).items() if k != "row"}
        status, body = server.feed("POST", "items", {"items": [pushed]})
        check("pushed as zurg places it, by digest: taken", status == 200 and not body.get("rejected") and not body.get("wants"), body)
        after = server.row(server.keys().get(ITEM["id"]))
        check("the film is named by the ids it is placed by: Sibling's Bond",
              after.get("guid") == SIBLINGS_BOND and "Sibling" in after.get("title", ""), (after.get("guid"), after.get("title")))
        check("on its own key", after.get("ratingKey") == key, after.get("ratingKey"))
        status, body = server.feed("POST", "items", {"items": [pushed]})
        check("pushed again, nothing changes", status == 200 and body.get("unchanged") == 1 and not body.get("updated"), body)
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
