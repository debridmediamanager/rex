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
# ffprobe's own answer for one clip as a playlist at 1080p and 720p and as a 360p MP4, H.264 and AAC in
# all three, so their layouts are equal (2027-01-02, FFmpeg's testsrc2 and sine).
QUALITY = json.load(open(os.path.join(HERE, "fixtures", "feed", "quality_probes_0102.json")))
INTERLACED = json.load(open(os.path.join(HERE, "fixtures", "feed", "live_interlaced_probe_1027.json")))


def item(probe, name="channels-red-hd"):
    path = "live-tv/channels/%s.m3u8" % name
    return {"id": "st-" + name, "path": path, "file": "%s/%s" % (MOUNT, path), "name": name,
            "media_info": probe, "display": {"title": name}}


def video(probe, ext):
    path = "youtube/clip.%s" % ext
    return {"id": "yt-clip", "path": path, "file": "%s/%s" % (MOUNT, path), "name": "clip",
            "media_info": probe, "probe": probe["format"]["format_name"] + str(probe["streams"][0]["height"]), "display": {"title": "clip"}}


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
        # A source that changes the quality it plays a title in names another file under the same id:
        # the layout is equal, and the row kept saying 1080p of a 360p MP4 (rex-addons' YouTube, 2027-01-02).
        def told(key):
            media = server.row(key)["Media"][0]
            pic = next(s for s in media["Part"][0]["Stream"] if s.get("streamType") == 1)
            return media.get("height"), media.get("videoResolution"), media.get("container"), pic.get("height"), os.path.basename(media["Part"][0]["file"])
        status, body = server.feed("POST", "items", {"items": [video(QUALITY["hls1080"], "m3u8")]})
        key = server.keys()["yt-clip"]
        high = told(key)
        check("a 1080p playlist is described as one", high[0] == 1080 and high[3] == 1080, high)
        size = lambda: server.row(key)["Media"][0]["Part"][0].get("size")
        high_size = size()
        for name, ext, height in (("hls720", "m3u8", 720), ("mp4360", "mp4", 360), ("hls1080", "m3u8", 1080)):
            status, body = server.feed("POST", "items", {"items": [video(QUALITY[name], ext)]})
            now = told(key)
            check("its %s takes the row over, details and all" % name,
                  status == 200 and (body or {}).get("updated") == 1 and server.keys()["yt-clip"] == key
                  and (now[0], now[3]) == (height, height) and now[4] == "clip." + ext, (body, now))
            status, body = server.feed("POST", "items", {"items": [video(QUALITY[name], ext)]})
            check("the same %s again changes nothing" % name, (body or {}).get("unchanged") == 1, body)
            digest = {k: v for k, v in video(QUALITY[name], ext).items() if k != "media_info"}
            status, body = server.feed("POST", "items", {"items": [digest]})
            check("nor does its digest alone, which rex kept", (body or {}).get("unchanged") == 1 and not (body or {}).get("wants"), body)
        check("back at 1080p it is told as it was, without the MP4's size", told(key) == high and size() == high_size, (told(key), high, size(), high_size))
        # Moved by a push without a probe: the details wait for one, and no client hears of it.
        bare = {k: v for k, v in video(QUALITY["mp4360"], "mp4").items() if k not in ("media_info", "probe")}
        server.feed("POST", "items", {"items": [bare]})
        check("what rex notes of the wait is not told to a client", "_moved" not in json.dumps(server.row(key)) and told(key)[4] == "clip.mp4", told(key))
        status, body = server.feed("POST", "items", {"items": [video(QUALITY["mp4360"], "mp4")]})
        check("and the next push that has a probe brings them", told(key)[0] == 360, (body, told(key)))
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
