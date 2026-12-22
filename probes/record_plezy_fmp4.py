#!/usr/bin/env python3
"""Record what a server answers Plezy's fragmented-MP4 HLS conversion
(`tests/fixtures/transcode/plezy_fmp4_s1436.json`).

Plezy 2.26.0 (lib/services/plex_client.dart `_buildTranscodeParams`) asks first for an HLS
target with `container=mp4` and video codecs av1,hevc,h264, audio aac,ac3,eac3,mp3, and falls
back to MPEG-TS (h264 only) when the decision's Media does not answer `container` mp4. Each case
sends the decision, `start.m3u8`, the session's media playlist, its init segment (`EXT-X-MAP`) and
the first two segments, and records every head, the playlists' text and each binary body's
length, SHA-256 and top-level MP4 boxes (never the bytes).

  p720-3mbps     Plezy's 720p 3 Mbps preset (directStream=0, videoResolution, the bitrate limitation)
  p1080-20mbps   its 1080p 20 Mbps preset
  original       Original after the server refused the file (directPlay=0, directStream=1)
  ts-fallback    the same 720p preset with Plezy's MPEG-TS fallback target

    record_plezy_fmp4.py <server> <token> <title> [--out FILE]

Run it over loopback against an unclaimed throwaway PMS (its `.LocalAdminToken`), never plexlab.
"""
import argparse
import hashlib
import json
import struct
import urllib.error
import urllib.parse
import urllib.request

FMP4 = ("add-transcode-target(type=videoProfile&context=streaming&protocol=hls&container=mp4"
        "&videoCodec=av1%2Chevc%2Ch264&audioCodec=aac%2Cac3%2Ceac3%2Cmp3)")
TS = ("add-transcode-target(type=videoProfile&context=streaming&protocol=hls&container=mpegts"
      "&videoCodec=h264&audioCodec=aac%2Cac3%2Ceac3%2Cmp3)")
SUBS = "add-transcode-target(type=subtitleProfile&context=streaming&protocol=hls&container=webvtt&subtitleCodec=webvtt)"
CASES = {
    "p720-3mbps": (FMP4, 3000, "1280x720", 75, False),
    "p1080-20mbps": (FMP4, 20000, "1920x1080", 100, False),
    "original": (FMP4, None, None, None, True),
    "ts-fallback": (TS, 3000, "1280x720", 75, False),
}


def boxes(data):
    out, at = [], 0
    while at + 8 <= len(data):
        size, kind = struct.unpack(">I4s", data[at:at + 8])
        if size == 1 and at + 16 <= len(data):
            size = struct.unpack(">Q", data[at + 8:at + 16])[0]
        out.append(kind.decode("latin-1"))
        if size < 8:
            break
        at += size
    return out


def query(rating_key, session, target, kbps, resolution, quality, original):
    extra = ["add-settings(DirectPlayStreamSelection=true)"]
    if kbps:
        extra.append("add-limitation(scope=videoCodec&scopeName=*&type=upperBound&name=video.bitrate&value=%d&replace=true)" % kbps)
    extra += [target, SUBS]
    pairs = [("hasMDE", "1"), ("path", "/library/metadata/%s" % rating_key), ("mediaIndex", "0"), ("partIndex", "0"),
             ("protocol", "hls"), ("fastSeek", "1"), ("directPlay", "0"), ("directStream", "1" if original else "0"),
             ("subtitleSize", "100"), ("audioBoost", "100"), ("location", "lan"), ("addDebugOverlay", "0"),
             ("autoAdjustQuality", "0")]
    if resolution:
        pairs += [("videoResolution", resolution), ("videoQuality", str(quality))]
    pairs += [("directStreamAudio", "1"), ("mediaBufferSize", "102400"), ("session", session), ("subtitles", "none"),
              ("Accept-Language", "en"), ("X-Plex-Session-Identifier", session + "-playback"),
              ("X-Plex-Client-Profile-Extra", "+".join(extra)), ("X-Plex-Incomplete-Segments", "1"),
              ("X-Plex-Features", "external-media,indirect-media"), ("X-Plex-Model", "standalone"), ("X-Plex-Language", "en"),
              ("X-Plex-Client-Profile-Name", "Generic"), ("X-Plex-Product", "Plezy"), ("X-Plex-Version", "2.26.0"),
              ("X-Plex-Client-Identifier", "recordplezyfmp4"), ("X-Plex-Platform", "Generic"), ("X-Plex-Device", "Linux"),
              ("X-Plex-Device-Name", "recorder")]
    return pairs


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("server")
    parser.add_argument("token")
    parser.add_argument("title")
    parser.add_argument("--out")
    args = parser.parse_args()

    def get(path, accept="application/json"):
        sep = "&" if "?" in path else "?"
        request = urllib.request.Request(args.server + path + sep + "X-Plex-Token=" + args.token, headers={"Accept": accept})
        try:
            with urllib.request.urlopen(request, timeout=120) as answer:
                return answer.status, list(answer.headers.items()), answer.read()
        except urllib.error.HTTPError as error:
            return error.code, list(error.headers.items()), error.read()

    _, _, raw = get("/library/sections/1/all")
    rating_key = [m for m in json.loads(raw)["MediaContainer"]["Metadata"] if m["title"].startswith(args.title)][0]["ratingKey"]
    recorded = {}
    for name, (target, kbps, resolution, quality, original) in CASES.items():
        session = "plezyfmp4-" + name
        pairs = query(rating_key, session, target, kbps, resolution, quality, original)
        qs = urllib.parse.urlencode(pairs, quote_via=urllib.parse.quote, safe="")
        exchanges = []

        def keep(path, status, headers, body, text=False):
            entry = {"path": path.split("?")[0], "status": status,
                     "headers": [[k, v] for k, v in headers if k.lower() not in ("date", "x-plex-token")]}
            if text:
                entry["body"] = body.decode("utf-8", "replace")
            else:
                entry["length"], entry["sha256"], entry["boxes"] = len(body), hashlib.sha256(body).hexdigest(), boxes(body)
            exchanges.append(entry)
            return body

        status, headers, body = get("/video/:/transcode/universal/decision?" + qs)
        decision = json.loads(body) if status == 200 else None
        exchanges.append({"path": "/video/:/transcode/universal/decision", "status": status, "body": decision})
        status, headers, master = get("/video/:/transcode/universal/start.m3u8?" + qs, accept="*/*")
        keep("/video/:/transcode/universal/start.m3u8", status, headers, master, True)
        variant = [line for line in master.decode().splitlines() if line and not line.startswith("#")]
        if variant:
            path = "/video/:/transcode/universal/" + variant[0]
            status, headers, playlist = get(path, accept="*/*")
            keep(path.split("?")[0], status, headers, playlist, True)
            lines = (playlist.decode() if status == 200 else "").splitlines()
            base = path.rsplit("/", 1)[0] + "/"
            maps = [line.split('URI="', 1)[1].split('"', 1)[0] for line in lines if line.startswith("#EXT-X-MAP")]
            segments = [line for line in lines if line and not line.startswith("#")][:2]
            for name_ in maps + segments:
                status, headers, data = get(base + name_, accept="*/*")
                keep(base + name_, status, headers, data)
        get("/video/:/transcode/universal/stop?session=" + session)
        recorded[name] = {"query": [[k, v] for k, v in pairs], "exchanges": exchanges}
        media = (decision or {}).get("MediaContainer", {}).get("Metadata", [{}])[0].get("Media", [{}])[0]
        streams = media.get("Part", [{}])[0].get("Stream", [])
        print(name, media.get("container"), media.get("protocol"),
              [(s.get("streamType"), s.get("decision"), s.get("codec"), s.get("width"), s.get("height"), s.get("channels")) for s in streams],
              [(e["path"].rsplit("/", 1)[-1], e["status"], e.get("length"), e.get("boxes")) for e in exchanges[1:]], flush=True)
    if args.out:
        json.dump({"_provenance": "record_plezy_fmp4.py", "title": args.title, "cases": recorded}, open(args.out, "w"), indent=1)


if __name__ == "__main__":
    main()
