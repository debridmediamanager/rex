#!/usr/bin/env python3
"""Record what a play queue keeps of a row the library loses, for its natural order and its
Up Next marker (`tests/fixtures/queue_removal_order_s1436.jsonl`).

Each leg makes its own queue of a show's season (one X-Plex-Client-Identifier per leg, so none
retires another) and removes episodes with `DELETE /library/metadata/{key}` (the file goes too),
or with `DELETE /playQueues/{id}/items/{item}`:

  shuffle   shuffle, remove a row from the library, unshuffle: does the row come back?
  marker    add one row with next=1 (the marker), remove it from the library, then shuffle
  member    add two rows with next=1, remove the first (not the marker), then the marker
  itemdel   shuffle, delete a queue item (not the selected one), unshuffle
  itemlib   shuffle, delete a queue item, then its row from the library, unshuffle

    record_queue_removal_order.py <server> <token> <season ratingKey> --out FILE

Episodes are taken in order from the season, never the selected first one. Run it against an
unclaimed throwaway PMS whose files may be deleted (`allowMediaDeletion=1`), never plexlab.
"""
import argparse
import json
import urllib.error
import urllib.parse
import urllib.request


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("server")
    parser.add_argument("token")
    parser.add_argument("season")
    parser.add_argument("--out", required=True)
    parser.add_argument("--legs", default="shuffle,marker,member,itemdel")
    args = parser.parse_args()
    out = open(args.out, "w")
    out.write(json.dumps({"_provenance": "record_queue_removal_order.py against an unclaimed throwaway PMS (see the fixture's reference); token and machine identifier redacted"}) + "\n")

    def call(step, method, path, client, leg):
        sep = "&" if "?" in path else "?"
        request = urllib.request.Request(args.server + path + sep + "X-Plex-Token=" + args.token, method=method,
                                         headers={"Accept": "application/json", "X-Plex-Client-Identifier": client})
        try:
            with urllib.request.urlopen(request, timeout=60) as answer:
                status, raw = answer.status, answer.read()
        except urllib.error.HTTPError as error:
            status, raw = error.code, error.read()
        try:
            body = json.loads(raw) if raw else None
        except ValueError:
            body = raw.decode("utf-8", "replace")[:300]
        text = json.dumps(body).replace(machine, "MACHINE") if machine else json.dumps(body)
        out.write(json.dumps({"leg": leg, "step": step, "method": method, "path": path.replace(machine, "MACHINE"), "client": client,
                              "status": status, "body": json.loads(text)}) + "\n")
        out.flush()
        summary = ""
        if isinstance(body, dict) and "MediaContainer" in body:
            mc = body["MediaContainer"]
            summary = "v%s sel=%s last=%s total=%s shuffled=%s [%s]" % (
                mc.get("playQueueVersion"), mc.get("playQueueSelectedItemID"), mc.get("playQueueLastAddedItemID"),
                mc.get("playQueueTotalCount"), mc.get("playQueueShuffled"),
                " ".join("%s:%s" % (m.get("playQueueItemID"), m.get("index")) for m in mc.get("Metadata", [])))
        print("%-8s %-28s %s %s" % (leg, step, status, summary), flush=True)
        return body

    machine = ""
    machine = json.load(urllib.request.urlopen(urllib.request.Request(args.server + "/identity", headers={"Accept": "application/json"})))["MediaContainer"]["machineIdentifier"]
    episodes = json.load(urllib.request.urlopen(urllib.request.Request(
        args.server + "/library/metadata/%s/children?X-Plex-Token=%s" % (args.season, args.token), headers={"Accept": "application/json"})))["MediaContainer"]["Metadata"]
    spare = [episode["ratingKey"] for episode in episodes[1:]]

    def uri(key):
        return urllib.parse.quote("server://%s/com.plexapp.plugins.library/library/metadata/%s" % (machine, key), safe="")

    def make(leg):
        client = "rqr-" + leg
        body = call("create", "POST", "/playQueues?type=video&uri=%s&shuffle=0&repeat=0&continuous=0&own=1" % uri(args.season), client, leg)
        return client, body["MediaContainer"]["playQueueID"], body

    def item_of(body, key):
        return [m["playQueueItemID"] for m in body["MediaContainer"]["Metadata"] if m["ratingKey"] == key][0]

    for leg in args.legs.split(","):
        client, queue, body = make(leg)
        read = lambda step: call(step, "GET", "/playQueues/%s?own=1" % queue, client, leg)
        if leg == "shuffle":
            gone = spare.pop(0)
            call("shuffle", "PUT", "/playQueues/%s/shuffle" % queue, client, leg)
            call("library delete %s" % gone, "DELETE", "/library/metadata/%s" % gone, client, leg)
            read("read after delete")
            call("unshuffle", "PUT", "/playQueues/%s/unshuffle" % queue, client, leg)
            read("read after unshuffle")
            call("shuffle again", "PUT", "/playQueues/%s/shuffle" % queue, client, leg)
            call("unshuffle again", "PUT", "/playQueues/%s/unshuffle" % queue, client, leg)
        elif leg == "marker":
            added = spare.pop()
            call("add next %s" % added, "PUT", "/playQueues/%s?uri=%s&next=1" % (queue, uri(added)), client, leg)
            call("library delete %s" % added, "DELETE", "/library/metadata/%s" % added, client, leg)
            read("read after delete")
            call("shuffle", "PUT", "/playQueues/%s/shuffle" % queue, client, leg)
            call("unshuffle", "PUT", "/playQueues/%s/unshuffle" % queue, client, leg)
        elif leg == "member":
            first, second = spare.pop(), spare.pop()
            call("add next %s" % first, "PUT", "/playQueues/%s?uri=%s&next=1" % (queue, uri(first)), client, leg)
            call("add next %s" % second, "PUT", "/playQueues/%s?uri=%s&next=1" % (queue, uri(second)), client, leg)
            read("read after adds")
            call("library delete %s (member)" % first, "DELETE", "/library/metadata/%s" % first, client, leg)
            read("read after member delete")
            call("library delete %s (marker)" % second, "DELETE", "/library/metadata/%s" % second, client, leg)
            read("read after marker delete")
            call("shuffle", "PUT", "/playQueues/%s/shuffle" % queue, client, leg)
        elif leg == "itemlib":
            shuffled = call("shuffle", "PUT", "/playQueues/%s/shuffle" % queue, client, leg)
            row = shuffled["MediaContainer"]["Metadata"][-1]
            call("item delete %s" % row["playQueueItemID"], "DELETE", "/playQueues/%s/items/%s" % (queue, row["playQueueItemID"]), client, leg)
            call("library delete %s" % row["ratingKey"], "DELETE", "/library/metadata/%s" % row["ratingKey"], client, leg)
            read("read after both deletes")
            call("unshuffle", "PUT", "/playQueues/%s/unshuffle" % queue, client, leg)
            read("read after unshuffle")
        elif leg == "itemdel":
            shuffled = call("shuffle", "PUT", "/playQueues/%s/shuffle" % queue, client, leg)
            victim = shuffled["MediaContainer"]["Metadata"][-1]["playQueueItemID"]
            call("item delete %s" % victim, "DELETE", "/playQueues/%s/items/%s" % (queue, victim), client, leg)
            read("read after item delete")
            call("unshuffle", "PUT", "/playQueues/%s/unshuffle" % queue, client, leg)
            read("read after unshuffle")


if __name__ == "__main__":
    main()
