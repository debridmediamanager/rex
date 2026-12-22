#!/usr/bin/env python3
"""A play queue's natural order and Up Next marker after the library loses one of its rows.

Measured on a throwaway PMS 1.43.6 with a season of eight episodes
(`tests/fixtures/queue_removal_order_s1436.jsonl`, `probes/record_queue_removal_order.py`), and
re-read here so a re-recorded fixture cannot drift silently:

- A row the library loses (`DELETE /library/metadata/{key}`) is gone from the order an unshuffle
  restores: shuffle, delete, unshuffle lists the survivors only.
- A queue item's own `DELETE /playQueues/{id}/items/{item}` is not: after an unshuffle that row
  is queued again, unless the library then loses it too.
- The Up Next marker (`playQueueLastAddedItemID`) moves to the tail of what is left of the
  block when its row goes, and is gone with the block's last row; the queue then shuffles.

rex kept the natural order and the marker as they were (`drop_from_queues`): an unshuffle brought
the dead row back, and a marker naming an item no longer queued refused every shuffle (404).

    python3 tests/test_queue_removal_order.py
"""
import json
import os
import sys

import test_parity_cycle84_f as base
from test_parity_cycle84_f import check, keys, make, read, request, start, stop

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = os.path.join(HERE, "fixtures", "queue_removal_order_s1436.jsonl")
# The Simpsons in catalog_ui.json: show 20001, its episodes in order.
SHOW = 20001
EPISODES = ["1001", "1002", "1003", "1004", "1005", "1006", "1010", "1011"]


def legs():
    """The fixture's exchanges by leg, each a list of (step, status, MediaContainer or None)."""
    out = {}
    for line in open(FIXTURE):
        entry = json.loads(line)
        if "leg" not in entry:
            continue
        body = entry.get("body")
        container = body.get("MediaContainer") if isinstance(body, dict) else None
        out.setdefault(entry["leg"], []).append((entry["step"], entry["status"], container))
    return out


def reference(recorded):
    def step(leg, name):
        return [container for label, _, container in recorded[leg] if label.startswith(name)][-1]

    def rows(container):
        return [str(row["ratingKey"]) for row in container.get("Metadata") or []]

    shuffle = recorded["shuffle"]
    gone = shuffle[2][0].split()[-1]
    restored = step("shuffle", "unshuffle")
    check("reference: an unshuffle after a library delete leaves the deleted row out",
          gone not in rows(restored) and restored["playQueueTotalCount"] == 7
          and rows(restored) == sorted(rows(restored), key=int), rows(restored))
    itemdel = recorded["itemdel"]
    victim = str([row for row in itemdel[1][2]["Metadata"] if row["playQueueItemID"] == int(itemdel[2][0].split()[-1])][0]["ratingKey"])
    after = step("itemdel", "unshuffle")
    check("reference: an unshuffle after a queue item's DELETE queues that row again",
          victim in rows(after) and after["playQueueTotalCount"] == len(itemdel[0][2]["Metadata"]), rows(after))
    both = recorded["itemlib"]
    gone_key = [label for label, _, _ in both if label.startswith("library delete")][0].split()[-1]
    restored = step("itemlib", "read after unshuffle")
    check("reference: a queue item's DELETE then the library's leaves the row out of the unshuffle",
          gone_key not in rows(restored) and restored["playQueueTotalCount"] == len(rows(restored))
          and step("itemlib", "read after both deletes")["playQueueVersion"] == 3, rows(restored))
    marker = recorded["marker"]
    check("reference: the marker is gone with its only row, and the queue shuffles",
          step("marker", "add next")["playQueueLastAddedItemID"]
          and "playQueueLastAddedItemID" not in step("marker", "read after delete")
          and [status for label, status, _ in marker if label == "shuffle"] == [200], marker[2:])
    added = step("member", "read after adds")
    block = [row["playQueueItemID"] for row in added["Metadata"][1:3]]
    member = step("member", "read after member delete")
    check("reference: a deleted marker row hands the marker to what is left of the block",
          added["playQueueLastAddedItemID"] == block[1] and member["playQueueLastAddedItemID"] == block[0],
          (block, member.get("playQueueLastAddedItemID")))
    check("reference: the block's last row going takes the marker with it",
          "playQueueLastAddedItemID" not in step("member", "read after marker delete")
          and [status for label, status, _ in recorded["member"] if label == "shuffle"] == [200])


def uri(port, key):
    return ("server%%3A%%2F%%2F%s%%2Fcom.plexapp.plugins.library%%2Flibrary%%2Fmetadata%%2F%s"
            % (base.machine(port), key))


def body(port, method, path, client):
    status, raw = request(port, method, path, client)
    return status, (json.loads(raw)["MediaContainer"] if status == 200 and raw else {})


def rex():
    process, port = start()
    try:
        client = "order-shuffle"
        queue = make(port, SHOW, client)
        body(port, "PUT", "/playQueues/%s/shuffle" % queue, client)
        request(port, "DELETE", "/library/metadata/1003")
        status, after = body(port, "PUT", "/playQueues/%s/unshuffle" % queue, client)
        listed = [str(row["ratingKey"]) for row in after.get("Metadata") or []]
        check("shuffle, a library delete, unshuffle: the deleted row stays out",
              status == 200 and listed == [key for key in EPISODES if key != "1003"]
              and after.get("playQueueTotalCount") == 7, (status, listed, after.get("playQueueTotalCount")))

        client = "order-itemdel"
        queue = make(port, SHOW, client)
        status, shuffled = body(port, "PUT", "/playQueues/%s/shuffle" % queue, client)
        last = shuffled["Metadata"][-1]
        request(port, "DELETE", "/playQueues/%s/items/%s" % (queue, last["playQueueItemID"]), client)
        status, after = body(port, "PUT", "/playQueues/%s/unshuffle" % queue, client)
        listed = [str(row["ratingKey"]) for row in after.get("Metadata") or []]
        check("a queue item's own DELETE: an unshuffle queues its row again",
              status == 200 and str(last["ratingKey"]) in listed and len(listed) == 7, listed)

        client = "order-itemlib"
        queue = make(port, SHOW, client)
        status, shuffled = body(port, "PUT", "/playQueues/%s/shuffle" % queue, client)
        # 1004: one no later leg uses (the shuffle's own order is random).
        last = [row for row in shuffled["Metadata"] if str(row["ratingKey"]) == "1004"][0]
        request(port, "DELETE", "/playQueues/%s/items/%s" % (queue, last["playQueueItemID"]), client)
        version = read(port, queue, client).get("version")
        request(port, "DELETE", "/library/metadata/%s" % last["ratingKey"])
        after_delete = read(port, queue, client).get("version")
        status, after = body(port, "PUT", "/playQueues/%s/unshuffle" % queue, client)
        listed = [str(row["ratingKey"]) for row in after.get("Metadata") or []]
        check("a queue item's DELETE, then its row's library delete: the unshuffle leaves it out",
              status == 200 and str(last["ratingKey"]) not in listed and after.get("playQueueTotalCount") == len(listed),
              (listed, after.get("playQueueTotalCount")))
        check("... and the library delete does not step a queue that no longer listed the row",
              version == after_delete, (version, after_delete))

        client = "order-marker"
        queue = make(port, SHOW, client)
        status, added = body(port, "PUT", "/playQueues/%s?uri=%s&next=1" % (queue, uri(port, "1010")), client)
        request(port, "DELETE", "/library/metadata/1010")
        state = read(port, queue, client)
        status, raw = request(port, "GET", "/playQueues/%s?own=1" % queue, client)
        container = json.loads(raw)["MediaContainer"]
        check("the marker's only row deleted: no playQueueLastAddedItemID",
              added.get("playQueueLastAddedItemID") and "playQueueLastAddedItemID" not in container,
              (added.get("playQueueLastAddedItemID"), container.get("playQueueLastAddedItemID")))
        status, _ = body(port, "PUT", "/playQueues/%s/shuffle" % queue, client)
        check("... and the queue shuffles again (200)", status == 200, status)

        client = "order-member"
        queue = make(port, SHOW, client)
        body(port, "PUT", "/playQueues/%s?uri=%s&next=1" % (queue, uri(port, "1006")), client)
        status, added = body(port, "PUT", "/playQueues/%s?uri=%s&next=1" % (queue, uri(port, "1005")), client)
        block = [row["playQueueItemID"] for row in added["Metadata"][1:3]]
        check("two adds with next=1: the block is 1005 then 1006, the marker its tail",
              [str(row["ratingKey"]) for row in added["Metadata"][1:3]] == ["1005", "1006"]
              and added.get("playQueueLastAddedItemID") == block[1], added.get("playQueueLastAddedItemID"))
        request(port, "DELETE", "/library/metadata/1006")
        status, raw = request(port, "GET", "/playQueues/%s?own=1" % queue, client)
        container = json.loads(raw)["MediaContainer"]
        check("the marker's row deleted: the marker moves to the block's remaining row",
              container.get("playQueueLastAddedItemID") == block[0], container.get("playQueueLastAddedItemID"))
        request(port, "DELETE", "/library/metadata/1005")
        status, raw = request(port, "GET", "/playQueues/%s?own=1" % queue, client)
        container = json.loads(raw)["MediaContainer"]
        check("the block's last row deleted: no marker, and the queue shuffles",
              "playQueueLastAddedItemID" not in container
              and request(port, "PUT", "/playQueues/%s/shuffle" % queue, client)[0] == 200,
              container.get("playQueueLastAddedItemID"))
        del state
    finally:
        stop(process)


def main():
    reference(legs())
    rex()
    passed = sum(base.results)
    print("PASS %d/%d queue removal order checks" % (passed, len(base.results)))
    return 0 if passed == len(base.results) else 1


if __name__ == "__main__":
    sys.exit(main())
