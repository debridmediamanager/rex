#!/usr/bin/env python3
"""Record which picture size a server converts to when a client caps only the bitrate
(`tests/fixtures/transcode/bitrate_presets_s1436.json`).

Plex Web's quality presets send `maxVideoBitrate` and the same bitrate as an `add-limitation` in
its profile extra, and no `videoResolution`. This asks the decision for every movie in section 1
at every bitrate below, in four forms:

  both   maxVideoBitrate and the add-limitation (Plex Web 4.162.1's preset)
  query  maxVideoBitrate alone
  extra  the add-limitation alone
  res    maxVideoBitrate with the videoResolution Plex Web's older presets named

and keeps each answer's output Media and streams (decision, codec, size, bitrate). With --start
it also starts the `both` form for the bitrates named and reads the first segment's size back
with ffprobe is left to the caller (the session's playlist is printed).

    record_bitrate_presets.py <server> <token> [--out FILE] [--protocol hls]

Run it over loopback against an unclaimed throwaway PMS (its `.LocalAdminToken`), never plexlab.
"""
import argparse
import json
import urllib.error
import urllib.parse
import urllib.request

BITRATES = [30000, 20000, 12000, 10000, 8000, 6000, 5000, 4000, 3500, 3000, 2500, 2000, 1500, 1200, 1000, 720, 500, 320, 208]
# Plex Web's older table: bitrate -> videoResolution (qualities in its bundle).
OLD_RESOLUTION = {208: "284x160", 320: "420x240", 720: "576x320", 1500: "720x480", 2000: "1280x720", 3000: "1280x720",
                  4000: "1280x720", 8000: "1920x1080", 10000: "1920x1080", 12000: "1920x1080", 20000: "1920x1080"}


def base_query(rating_key, session, protocol):
    return [
        ("hasMDE", "1"), ("path", "/library/metadata/%s" % rating_key), ("mediaIndex", "0"), ("partIndex", "0"),
        ("protocol", protocol), ("fastSeek", "1"), ("directPlay", "0"), ("directStream", "1"), ("subtitleSize", "100"),
        ("audioBoost", "100"), ("location", "lan"), ("addDebugOverlay", "0"), ("autoAdjustQuality", "0"),
        ("directStreamAudio", "1"), ("autoAdjustSubtitle", "1"), ("mediaBufferSize", "102400"), ("session", session),
        ("subtitles", "auto"), ("Accept-Language", "en"), ("X-Plex-Session-Identifier", session + "x"),
        ("X-Plex-Incomplete-Segments", "1"), ("X-Plex-Product", "Plex Web"), ("X-Plex-Version", "4.162.1"),
        ("X-Plex-Client-Identifier", "recordpresets"), ("X-Plex-Platform", "Chrome"), ("X-Plex-Platform-Version", "158.0"),
        ("X-Plex-Features", "external-media,indirect-media,hub-style-list"), ("X-Plex-Model", "standalone"),
        ("X-Plex-Device", "Windows"), ("X-Plex-Device-Name", "Chrome"), ("X-Plex-Language", "en"),
    ]


def extra(protocol, bitrate):
    target = "append-transcode-target-codec(type=videoProfile&context=streaming&videoCodec=h264%%2Chevc&audioCodec=aac&protocol=%s)" % protocol
    if bitrate is None:
        return target
    return "add-limitation(scope=videoCodec&scopeName=*&type=upperBound&name=video.bitrate&value=%d&replace=true)+%s" % (bitrate, target)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("server")
    parser.add_argument("token")
    parser.add_argument("--out")
    parser.add_argument("--protocol", default="hls")
    parser.add_argument("--bisect", action="store_true", help="also find, per movie, the lowest bitrate keeping each size")
    args = parser.parse_args()

    def get(path):
        sep = "&" if "?" in path else "?"
        request = urllib.request.Request(args.server + path + sep + "X-Plex-Token=" + args.token, headers={"Accept": "application/json"})
        for attempt in range(4):
            try:
                with urllib.request.urlopen(request, timeout=120) as answer:
                    return answer.status, json.load(answer)
            except urllib.error.HTTPError as error:
                return error.code, None
            except TimeoutError:
                if attempt == 3:
                    raise

    _, listing = get("/library/sections/1/all")
    movies = listing["MediaContainer"]["Metadata"]
    sources, rows = {}, []
    for movie in movies:
        media = movie["Media"][0]
        _, detail = get("/library/metadata/%s" % movie["ratingKey"])
        video = [s for s in detail["MediaContainer"]["Metadata"][0]["Media"][0]["Part"][0]["Stream"] if s["streamType"] == 1][0]
        sources[movie["title"]] = {k: media.get(k) for k in ("width", "height", "bitrate", "videoFrameRate", "audioCodec", "audioChannels")}
        sources[movie["title"]]["frameRate"] = video.get("frameRate")
        sources[movie["title"]]["videoBitrate"] = video.get("bitrate")
        for bitrate in BITRATES:
            for form in ("both", "query", "extra", "res"):
                if form == "res" and bitrate not in OLD_RESOLUTION:
                    continue
                session = "presets-%s-%s-%d" % (movie["ratingKey"], form, bitrate)
                query = base_query(movie["ratingKey"], session, args.protocol)
                query.append(("X-Plex-Client-Profile-Extra", extra(args.protocol, None if form == "query" or form == "res" else bitrate)))
                if form != "extra":
                    query.append(("maxVideoBitrate", str(bitrate)))
                if form == "res":
                    query.append(("videoResolution", OLD_RESOLUTION[bitrate]))
                status, body = get("/video/:/transcode/universal/decision?" + urllib.parse.urlencode(query, quote_via=urllib.parse.quote, safe=""))
                row = {"title": movie["title"], "bitrate": bitrate, "form": form, "status": status,
                       "maxVideoBitrate": None if form == "extra" else bitrate,
                       "videoResolution": OLD_RESOLUTION[bitrate] if form == "res" else None}
                if body:
                    mc = body["MediaContainer"]
                    row["codes"] = [mc.get("generalDecisionCode"), mc.get("transcodeDecisionCode")]
                    out = mc.get("Metadata", [{}])[0].get("Media", [{}])[0]
                    row["media"] = {k: out.get(k) for k in ("container", "protocol", "width", "height", "videoResolution", "bitrate", "videoCodec", "audioCodec", "audioChannels")}
                    for stream in out.get("Part", [{}])[0].get("Stream", []):
                        kind = {1: "video", 2: "audio"}.get(stream.get("streamType"))
                        if kind:
                            row[kind] = {k: stream.get(k) for k in ("decision", "codec", "width", "height", "bitrate", "channels", "frameRate")}
                rows.append(row)
                v = row.get("video", {})
                print("%-30s %6d %-5s %s %s %sx%s %sk | audio %s" % (movie["title"], bitrate, form, status, v.get("decision"), v.get("width"), v.get("height"), v.get("bitrate"),
                                                                    (row.get("audio") or {}).get("decision")), flush=True)
    thresholds = []
    if args.bisect:
        def size_at(movie, bitrate):
            session = "presets-bisect-%s-%d" % (movie["ratingKey"], bitrate)
            query = base_query(movie["ratingKey"], session, args.protocol)
            query.append(("X-Plex-Client-Profile-Extra", extra(args.protocol, bitrate)))
            query.append(("maxVideoBitrate", str(bitrate)))
            _, body = get("/video/:/transcode/universal/decision?" + urllib.parse.urlencode(query, quote_via=urllib.parse.quote, safe=""))
            out = body["MediaContainer"]["Metadata"][0]["Media"][0]
            video = [s for s in out["Part"][0]["Stream"] if s.get("streamType") == 1][0]
            return (video.get("width"), video.get("height"))
        for movie in movies:
            # Each step down the measured rows: the lowest bitrate that still answers the larger size.
            sizes = []
            for bitrate in sorted(BITRATES):
                sizes.append((bitrate, size_at(movie, bitrate)))
            for (low, small), (high, large) in zip(sizes, sizes[1:]):
                if small == large:
                    continue
                while high - low > 1:
                    middle = (low + high) // 2
                    if size_at(movie, middle) == large:
                        high = middle
                    else:
                        low = middle
                thresholds.append({"title": movie["title"], "below": list(small), "size": list(large), "lowest": high})
                print("%-30s %s from %d kbps (%s below)" % (movie["title"], large, high, small), flush=True)
    result = {"_provenance": "record_bitrate_presets.py against an unclaimed, offline PMS (see the fixture's reference)",
              "query": base_query("<key>", "<session>", args.protocol), "extra": extra(args.protocol, 0), "sources": sources, "rows": rows, "thresholds": thresholds}
    if args.out:
        json.dump(result, open(args.out, "w"), indent=1)


if __name__ == "__main__":
    main()
