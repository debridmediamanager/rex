#!/usr/bin/env python3
"""A source's new probe of a changed file replaces the row's streams.

A Stremio addon's live channel comes back from another mirror with another stream layout
(rex-stremio re-probes it then, 2026-10-24), and the conversion maps tracks by the probe's
indexes: rex kept the first probe's streams, so the channel failed every play after its first
mirror was gone. `fixtures/feed/live_mirror_probes_1024.json` holds two real layouts.

    python3 tests/test_feed_probe_changed.py   # test_feed_display.py runs it too, as CI does
"""
import json
import os
import shutil
import sys
import tempfile

from test_feed import MOUNT, Bytes, Server, catalog, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
PROBES = json.load(open(os.path.join(HERE, "fixtures", "feed", "live_mirror_probes_1024.json")))
INTERLACED = json.load(open(os.path.join(HERE, "fixtures", "feed", "live_interlaced_probe_1027.json")))


def item(probe, name="channels-red-hd"):
    path = "live-tv/channels/%s.m3u8" % name
    return {"id": "st-" + name, "path": path, "file": "%s/%s" % (MOUNT, path), "name": name,
            "media_info": probe, "display": {"title": name}}


def scan_type(server, key):
    media = server.row(key).get("Media") or [{}]
    return next((s.get("scanType") for s in (media[0].get("Part") or [{}])[0].get("Stream") or [] if s.get("streamType") == 1), None)


def streams(server, key):
    media = server.row(key).get("Media") or [{}]
    return [(s.get("index"), s.get("codec")) for s in (media[0].get("Part") or [{}])[0].get("Stream") or [] if "index" in s]


def part_of(server, key):
    media = server.row(key).get("Media") or [{}]
    return (media[0].get("Part") or [{}])[0]


def part_streams(server, key):
    return part_of(server, key).get("Stream") or []


def layout(probe):
    """Its video then its audio streams, as rex lists a Part's: index and codec."""
    return [(s["index"], s["codec_name"]) for kind in ("video", "audio") for s in probe["streams"] if s["codec_type"] == kind]


def run():
    bytes_port = serve(Bytes().handler())
    work = tempfile.mkdtemp(prefix="rex-probe-changed-")
    catalog(work)
    server = Server(work, bytes_port)
    try:
        status, body = server.feed("POST", "items", {"items": [item(PROBES["first"])]})
        check("the channel is created", status == 200 and (body or {}).get("created") == 1, (status, body))
        key = server.keys()["st-channels-red-hd"]
        first = streams(server, key)
        check("its streams are the first mirror's", [s for s in first if s[1] in ("aac", "h264")] == layout(PROBES["first"]), first[:4])
        # A subtitle the person uploaded and picked survives the row's new streams: building the
        # Part again dropped it, and with 613412ff ordering a recording's variants best first,
        # every multi-variant HLS title was built again once, on its first push after the update.
        srt = "1\n00:00:01,000 --> 00:00:02,500\nhello\n\n".encode()
        uploaded, _ = server.request("/library/metadata/%s/subtitles?title=mine.srt&format=srt" % key, "POST", srt)
        mine = next((s for s in part_streams(server, key) if s.get("streamType") == 3), {})
        picked, _ = server.request("/library/parts/%s?subtitleStreamID=%s" % (part_of(server, key).get("id"), mine.get("id")), "PUT")
        check("a subtitle is uploaded and picked", uploaded == 200 and picked == 200 and mine.get("id"), (uploaded, picked, mine))
        status, body = server.feed("POST", "items", {"items": [item(PROBES["second"])]})
        check("a probe with another layout updates the row", status == 200 and (body or {}).get("updated") == 1, (status, body))
        kept = [s for s in part_streams(server, key) if s.get("streamType") == 3]
        check("the uploaded subtitle is still there, still picked, on its id",
              [(s.get("id"), s.get("title"), bool(s.get("selected"))) for s in kept] == [(mine.get("id"), "mine", True)], kept)
        second = streams(server, key)
        check("its streams are the second mirror's, on the same row",
              server.keys()["st-channels-red-hd"] == key and [s for s in second if s[1] in ("aac", "h264")] == layout(PROBES["second"]),
              second[:4])
        status, body = server.feed("POST", "items", {"items": [item(PROBES["second"])]})
        check("the same probe again changes nothing", status == 200 and (body or {}).get("unchanged") == 1, (status, body))
        # A channel probed once with no field_order, then again with it on the same layout: the row
        # takes it, so the conversion knows to deinterlace (rex-live-sports 6758680; rex-fun kept
        # scanType None on 683 of 716 channels, as only a layout change replaced the streams).
        status, body = server.feed("POST", "items", {"items": [item(INTERLACED["before"], "eleven-1")]})
        key = server.keys()["st-eleven-1"]
        check("a channel probed without field_order has no scanType", status == 200 and scan_type(server, key) is None, scan_type(server, key))
        status, body = server.feed("POST", "items", {"items": [item(INTERLACED["after"], "eleven-1")]})
        check("its probe with field_order tt makes its video interlaced, on the same row",
              status == 200 and (body or {}).get("updated") == 1 and server.keys()["st-eleven-1"] == key
              and scan_type(server, key) == "interlaced", (body, scan_type(server, key)))
        status, body = server.feed("POST", "items", {"items": [item(INTERLACED["after"], "eleven-1")]})
        check("the same interlaced probe again changes nothing", status == 200 and (body or {}).get("unchanged") == 1, (status, body))
    finally:
        server.stop()
        if not os.environ.get("REX_KEEP_TMP"):
            shutil.rmtree(work, ignore_errors=True)


def main():
    run()
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
