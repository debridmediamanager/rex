#!/usr/bin/env python3
"""A cast's receiver plays a source's HLS item (mrapierre, rex#21).

The receiving device is the client in a cast. Three things it met on a live 165-channel library:

    extra    the Plex Cast receiver joins its `X-Plex-Client-Profile-Extra` directives with `+`,
             and leaves it unencoded in its query. rex decoded it to a space and read only the first
             directive, so the target the receiver named was never there. A real PMS reads them all
             (`spaced_extra_s1436.json`); the Extra is a refused cast's own.
    default  a profile naming no streaming target (Generic, Universal TV), with no Extra, was
             refused every HLS item: "No conversion profile found for protocol http."
    stamps   an MPEG-TS source whose first P-frame after each keyframe carries no PTS or DTS.
             Matroska takes no packet without a time, so FFmpeg died on it.
    mixed    an item whose parts are a file and a playlist, in either order: each part is decided,
             read and converted as what it is, not as the container the Media names.
    dovi     a Dolby Vision profile 5 channel asked over http by a profile with only an HLS target
             was refused for want of a profile (4005), not for its colour (2003).

    python3 tests/test_cast_live_hls.py      # REX_TRANSCODER=/path/to/ffmpeg optional
"""
import http.client
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import urllib.parse

import test_http_mkv as hm
import test_native_transcode as nt
from test_native_transcode import FFMPEG, FFPROBE, MEDIA, check, get, start_server

# What the receiver (product "Plex Cast", platform "Chromecast", 5.0.0) sent, by mrapierre's
# capture of a refused cast: the first 1500 of its 2,759 characters, cut at the last whole directive.
CHROMECAST_EXTRA = json.load(open(os.path.join(nt.ROOT, "tests/fixtures/decisions/chromecast_cast_extra.json")))["extra"]


def strip_stamps(path):
    """Take the PTS and DTS out of the first video PES after each keyframe's, in place, as the
    source leaves them out: the header keeps its length, its flags say none, stuffing fills it."""
    data = bytearray(open(path, "rb").read())
    after_key, stripped = False, 0
    for at in range(0, len(data) - 187, 188):
        if not data[at + 1] & 0x40:
            continue
        control, start = data[at + 3] >> 4 & 3, at + 4
        random_access = False
        if control & 2:
            random_access = data[start] > 0 and bool(data[start + 1] & 0x40)
            start += 1 + data[start]
        if data[start:start + 3] != b"\0\0\1" or data[start + 3] & 0xF0 != 0xE0:
            continue
        if random_access:
            after_key = True
        elif after_key:
            after_key = False
            data[start + 7] &= 0x3F
            length = data[start + 8]
            data[start + 9:start + 9 + length] = b"\xff" * length
            stripped += 1
    open(path, "wb").write(data)
    return stripped


def packets(path):
    out = subprocess.run([FFPROBE, "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts,dts",
                          "-of", "csv=p=0", path], capture_output=True, text=True).stdout.split()
    return [line.rstrip(",").split(",") for line in out]


def answer(port, name, protocol, key, session, raw=None, **extra):
    """The decision for a request with no Extra, or with `raw`'s bytes as it."""
    query = [pair for pair in hm.profile_query(name, protocol, key, session, **extra) if pair[0] != "X-Plex-Client-Profile-Extra"]
    path = "/video/:/transcode/universal/decision?" + urllib.parse.urlencode(query)
    status, _, body = get(port, path + ("&X-Plex-Client-Profile-Extra=" + raw if raw else ""))
    container = json.loads(body)["MediaContainer"] if status == 200 else {"status": status}
    media = container.get("Metadata", [{}])[0].get("Media", [{}])[0]
    return container.get("generalDecisionCode"), media, container.get("transcodeDecisionText") or container.get("generalDecisionText")


def run(scratch):
    h264 = ["-c:v", "libx264", "-preset", "ultrafast", "-g", "48", "-pix_fmt", "yuv420p"]
    # I P B B B P, the order the measured sources use: a frame's place cannot be read off its neighbours.
    ipbbb = ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
             "-x264-params", "keyint=48:min-keyint=48:scenecut=0:bframes=3:b-adapt=0:b-pyramid=0"]
    aac = ["-c:a", "aac", "-ac", "2"]
    plain = hm.live_row("101", "cast-plain", hm.make_channel(scratch, "cast-plain", h264, aac, seconds=120))
    gaps = hm.live_row("102", "cast-gaps", hm.make_channel(scratch, "cast-gaps", ipbbb, aac, seconds=120))
    # One B-frame: the same packet belongs two frames later, not four.
    ipb = ipbbb[:-1] + [ipbbb[-1].replace("bframes=3", "bframes=1")]
    gaps_one = hm.live_row("103", "cast-gaps-one", hm.make_channel(scratch, "cast-gaps-one", ipb, aac, seconds=120))
    for name in hm.CHANNELS["cast-gaps-one.m3u8"]["segments"]:
        strip_stamps(MEDIA[name])
    stripped = sum(strip_stamps(MEDIA[name]) for name in hm.CHANNELS["cast-gaps.m3u8"]["segments"])
    joined = os.path.join(scratch, "joined.ts")
    with open(joined, "wb") as out:
        for name in hm.CHANNELS["cast-gaps.m3u8"]["segments"][:5]:
            out.write(open(MEDIA[name], "rb").read())
    check("the fixture channel leaves out timestamps", stripped > 40 and any("N/A" in p for p in packets(joined)), "%d frames" % stripped)
    MEDIA["file.mkv"] = os.path.join(scratch, "file.mkv")
    nt.make_clip(MEDIA["file.mkv"], h264, aac, hm.DURATION)
    film = hm.file_row("201", "file.mkv", nt.probe(MEDIA["file.mkv"])["streams"])

    channel = hm.live_row("104", "cast-mixed", hm.make_channel(scratch, "cast-mixed", h264, aac, seconds=600))
    dovi = hm.live_row("105", "cast-dovi", nt.probe(MEDIA["file.mkv"])["streams"])
    dovi["Media"][0]["videoCodec"] = "hevc"
    dovi["Media"][0]["Part"][0]["Stream"][0].update({"codec": "hevc", "DOVIPresent": True, "DOVIProfile": 5})
    mixed = [mixed_row("301", film, channel), mixed_row("302", channel, film)]

    catalog = os.path.join(scratch, "catalog.json")
    json.dump({"machineIdentifier": "0000000000000000000000000000000000000021", "friendlyName": "rex-cast-live",
               "sections": [{"key": "1", "type": "movie", "title": "Clips", "uuid": "0" * 38 + "21"}],
               "items": [plain, gaps, gaps_one, film, dovi, *mixed]}, open(catalog, "w"))
    source_port = nt.free_port()
    httpd = hm.Quiet(("127.0.0.1", source_port), hm.Source)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    port, process, log = start_server(catalog, source_port, True, scratch)
    try:
        cases(port, scratch, log)
    finally:
        process.terminate()
        process.wait()
        httpd.shutdown()
    failed = [label for label, ok in nt.results if not ok]
    print("\n%d/%d passed" % (len(nt.results) - len(failed), len(nt.results)))
    if failed:
        with open(log, encoding="utf-8", errors="replace") as handle:
            print("rex log (last 60 lines):\n" + "".join(handle.readlines()[-60:]))
    return 1 if failed else 0


def mixed_row(key, first, second):
    """One item of two parts, `first`'s then `second`'s; its Media is the first's, as a push's is."""
    item = json.loads(json.dumps(first))
    item.update({"ratingKey": key, "key": "/library/metadata/" + key, "title": "Mixed " + key,
                 "guid": "plex://movie/%024d" % int(key)})
    media = item["Media"][0]
    media["id"] = int(key) * 100
    media["Part"] += json.loads(json.dumps(second["Media"][0]["Part"]))
    for index, part in enumerate(media["Part"]):
        if part["container"] == "hls":
            part.pop("duration")  # a live channel's probe has none (`fixtures/hls`)
        part["id"] = int(key) * 10 + index
        part["key"] = "/library/parts/%d/1700000000/file.%s" % (part["id"], part["container"])
        for stream in part["Stream"]:
            stream["id"] = part["id"] * 100 + stream["streamType"]
    return item


def part_read(port, path):
    """A Part's GET, a redirect not followed."""
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    connection.request("GET", path)
    response = connection.getresponse()
    answered = response.status, response.getheader("Location") or "", response.read()
    connection.close()
    return answered


def mixed_parts(port, scratch):
    print("an item of a file and a playlist")
    whole = open(MEDIA["file.mkv"], "rb").read()
    for key, order in (("301", ("file", "playlist")), ("302", ("playlist", "file"))):
        for index, kind in enumerate(order):
            label = "%s, part %d of %s" % (kind, index, " + ".join(order))
            asked = {"partIndex": str(index), "mediaIndex": "0", "directPlay": "1", "maxVideoBitrate": "20000", "videoResolution": "1920x1080"}
            for mde in ("0", "1"):
                code, media, text = answer(port, "Roku", "http", key, "mixed-%s-%d-mde%s" % (key, index, mde), hasMDE=mde, **asked)
                decision = media.get("Part", [{}])[0].get("decision")
                if kind == "file":
                    # An answer to hasMDE carries `mdeDecisionCode` alone.
                    check("%s, hasMDE=%s: direct played" % (label, mde), code in (1000, None) and decision == "directplay" and media.get("container") == "mkv", "%s %s %s %s" % (code, decision, media.get("container"), text))
                else:
                    check("%s, hasMDE=%s: converted" % (label, mde), code == 1001 and decision == "transcode", "%s %s %s" % (code, decision, text))
            status, location, body = part_read(port, "/library/parts/%d/1700000000/file" % (int(key) * 10 + index))
            if kind == "file":
                check("%s: its read is the file" % label, status == 200 and body == whole, "%s, %d bytes" % (status, len(body)))
                continue
            check("%s: its read is a conversion" % label, status == 302 and "/universal/start.m3u8?" in location and "partIndex=%d&" % index in location, "%s %s" % (status, location[:60]))
            for name, protocol in (("Plex Desktop", "http"), ("Android", "hls")):
                session = "mixed-%s-%d-%s" % (key, index, protocol)
                query = hm.profile_query(name, protocol, key, session, partIndex=str(index), mediaIndex="0")
                hm.decide(port, query)
                ok, path = hm.segment_bytes(port, protocol, query, session, scratch, session)
                check("%s: %s plays it, picture and sound" % (label, name), ok and hm.decodes(path) and hm.decodes(path, "a"), "%d bytes" % os.path.getsize(path))
                if protocol == "hls":
                    listed = get(port, "/video/:/transcode/universal/session/%s/base/index.m3u8" % session)[2]
                    check("%s: it is live, not as long as the file" % label, b"#EXTINF" in listed and b"#EXT-X-ENDLIST" not in listed, "%d segments" % listed.count(b"#EXTINF"))
                get(port, "/video/:/transcode/universal/stop", [("session", session)])


def cases(port, scratch, log):
    mixed_parts(port, scratch)

    print("a Dolby Vision profile 5 channel")
    # An FFmpeg with tonemapx converts it (`test_native_transcode.py`), whatever protocol was asked.
    tonemapx = nt.wait_for_log(log, r"tonemapx=(true|false)") == "true"
    for protocol in ("http", "hls", "http,hls"):
        code, media, text = answer(port, "Generic", protocol, "105", "dovi-" + protocol.replace(",", "-"))
        check("Generic asking %s is %s" % (protocol, "converted" if tonemapx else "refused for its colour"),
              code == 1001 if tonemapx else code == 2000 and "DoVi (Profile 5)" in text, "%s %s" % (code, text))

    print("the receiver's own Extra")
    directives = [urllib.parse.quote(directive, safe="") for directive in CHROMECAST_EXTRA.split("+")]
    code, media, text = answer(port, "Generic", "http", "101", "extra-live", raw="+".join(directives))
    check("the receiver's Extra converts a live channel to its Matroska", code == 1001 and media.get("container") == "mkv", "%s %s %s" % (code, media.get("container"), text))
    recorded = json.load(open(os.path.join(nt.ROOT, "tests/fixtures/decisions/spaced_extra_s1436.json")))["rows"]
    joins = {"plus": "+", "encoded plus": "%2B", "encoded space": "%20"}
    for row in recorded:
        label = row["joined_by"]
        raw = joins[label].join(directives) if label in joins else directives[0]
        code, media, text = answer(port, "Generic", "http", "201", "extra-" + label.replace(" ", "-"), raw=raw, maxVideoBitrate="1000", videoResolution="640x360")
        check("a file, %s: decided as the reference" % label, (code, media.get("container")) == (row["generalDecisionCode"], row["Media"]["container"]),
              "%s %s, the reference %s %s" % (code, media.get("container"), row["generalDecisionCode"], row["Media"]["container"]))

    print("a profile that names no streaming target")
    for name in ("Generic", "Universal TV"):
        for protocol in ("http", "hls", "*"):
            session = "none-%s-%s" % (name.split()[0], "any" if protocol == "*" else protocol)
            code, media, text = answer(port, name, protocol, "101", session)
            check("%s asking %s converts a live channel over HLS" % (name, protocol), code == 1001 and media.get("protocol") == "hls", "%s %s %s" % (code, media.get("protocol"), text))
        code, media, text = answer(port, name, "http", "201", "none-file-%s" % name.split()[0], maxVideoBitrate="1000", videoResolution="640x360")
        check("%s asking http for a file is refused as before" % name, code == 2000 and "No conversion profile" in text, "%s %s" % (code, text))
    session = "none-play"
    query = [p for p in hm.profile_query("Generic", "http", "101", session) if p[0] != "X-Plex-Client-Profile-Extra"]
    hm.decide(port, query)
    ok, path = hm.segment_bytes(port, "hls", query, session, scratch, session)
    check("Generic's segment decodes", ok and hm.decodes(path), "%d bytes" % os.path.getsize(path))

    print("frames without a timestamp")
    for key, label in (("101", "every frame stamped"), ("102", "frames left unstamped"), ("103", "left unstamped, one B-frame")):
        session = "stamps-%s" % key
        query = hm.profile_query("Chromecast", "http", key, session)
        hm.decide(port, query)
        path = os.path.join(scratch, session + ".mkv")
        status, _, data = hm.read_stream(port, query, 50_000_000, 25, path)
        rows = packets(path)
        dts = [int(row[1]) for row in rows if len(row) > 1 and row[1] != "N/A"]
        check("%s: a cast plays on past ten seconds" % label, status == 200 and hm.last_pts(path) > 12, "%.1f s, %d frames" % (hm.last_pts(path), len(rows)))
        check("%s: its frames come in order" % label, len(dts) > 100 and all(a < b for a, b in zip(dts, dts[1:])), "%d" % len(dts))
        # The read stops at a time, so the file may be cut inside a block: FFmpeg says so and nothing else.
        said = subprocess.run([FFMPEG, "-v", "error", "-i", path, "-f", "null", "-"], capture_output=True).stderr.decode(errors="replace")
        wrong = [line for line in said.splitlines() if line.strip() and not line.endswith("File ended prematurely")]
        check("%s: it decodes without an error" % label, not wrong, " ".join(wrong)[:300])
        get(port, "/video/:/transcode/universal/stop", [("session", session)])
        # An FFmpeg that dies before its first byte is replaced by one converting the video, which hides it.
        said = [line for line in open(log, encoding="utf-8", errors="replace") if session in line]
        check("%s: one FFmpeg carries it, with no muxer error" % label,
              sum("stream from" in line for line in said) == 1 and not any("exited" in line for line in said),
              " ".join(line.split("INFO")[-1].strip()[:120] for line in said if "exited" in line)[:160])


def main():
    if not FFMPEG or not FFPROBE:
        print("SKIP: no ffmpeg (set REX_TRANSCODER)")
        return 0
    scratch = tempfile.mkdtemp(prefix="rex-cast-live-test-")
    try:
        return run(scratch)
    finally:
        if os.environ.get("REX_KEEP_TMP"):
            print("scratch kept: %s" % scratch)
        else:
            shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
