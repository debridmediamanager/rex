#!/usr/bin/env python3
"""Record what a server answers Plex Web's soft-subtitle request when it comes before the
conversion runs (rex#23): `tests/fixtures/transcode/web_soft_subtitles_early_s1436.json`.

Plex Web 4.162.1 mounts its subtitle renderer as soon as the decision lands and fetches
`/video/:/transcode/universal/subtitles` with the start's own query, beside (and often before)
`start.mpd`. Each case below sends the decision (or not), then the subtitles request, and
records the answer's head and when its `Dialogue` lines came, relative to the first request:

  nodecision  the subtitles request alone
  nostart     the decision, then the subtitles request; no start.mpd
  late        the decision, the subtitles request, start.mpd 6 s later, then segments 0-3
  race        the decision, start.mpd, and the subtitles request 0.3 s into start.mpd

    record_early_subtitles.py <server> <token> <title> [--out FILE]

The item is an mkv whose first subtitle is an embedded SRT; it is selected first. Run it over
loopback against an unclaimed throwaway PMS (its `.LocalAdminToken`), never plexlab.
"""
import argparse
import http.client
import json
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid


def query(rating_key, session):
    return [
        ("hasMDE", "1"), ("path", "/library/metadata/%s" % rating_key), ("mediaIndex", "0"), ("partIndex", "0"),
        ("protocol", "dash"), ("fastSeek", "1"), ("directPlay", "0"), ("directStream", "1"), ("subtitleSize", "100"),
        ("audioBoost", "100"), ("location", "lan"), ("addDebugOverlay", "0"), ("autoAdjustQuality", "0"),
        ("directStreamAudio", "1"), ("autoAdjustSubtitle", "1"), ("mediaBufferSize", "102400"), ("session", session),
        ("subtitles", "auto"), ("Accept-Language", "en"), ("X-Plex-Session-Identifier", session + "x"),
        ("X-Plex-Client-Profile-Extra", "append-transcode-target-codec(type=videoProfile&context=streaming&videoCodec=h264%2Chevc&audioCodec=aac&protocol=dash)"),
        ("X-Plex-Incomplete-Segments", "1"), ("X-Plex-Product", "Plex Web"), ("X-Plex-Version", "4.162.1"),
        ("X-Plex-Client-Identifier", "recordearly"), ("X-Plex-Platform", "Chrome"), ("X-Plex-Platform-Version", "158.0"),
        ("X-Plex-Features", "external-media,indirect-media,hub-style-list"), ("X-Plex-Model", "standalone"),
        ("X-Plex-Device", "Windows"), ("X-Plex-Device-Name", "Chrome"), ("X-Plex-Language", "en"),
    ]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("server")
    parser.add_argument("token")
    parser.add_argument("title")
    parser.add_argument("--out")
    args = parser.parse_args()

    def req(path, method="GET", timeout=60):
        sep = "&" if "?" in path else "?"
        return urllib.request.urlopen(urllib.request.Request(
            args.server + path + sep + "X-Plex-Token=" + args.token, method=method,
            headers={"Accept": "application/json"}), timeout=timeout)

    items = json.load(req("/library/sections/1/all"))["MediaContainer"]["Metadata"]
    rating_key = [item for item in items if item["title"] == args.title][0]["ratingKey"]
    meta = json.load(req("/library/metadata/%s" % rating_key))["MediaContainer"]["Metadata"][0]
    identity = json.load(req("/identity"))["MediaContainer"]
    part = meta["Media"][0]["Part"][0]
    subtitle = [stream for stream in part["Stream"] if stream["streamType"] == 3][0]
    req("/library/parts/%s?subtitleStreamID=%s&allParts=1" % (part["id"], subtitle["id"]), "PUT").read()

    cases = {}
    for case in ("nodecision", "nostart", "late", "race"):
        session = "early-%s-%s" % (case, uuid.uuid4().hex[:6])
        qs = urllib.parse.urlencode(query(rating_key, session))
        events, start = [], time.time()

        def log(*event, events=events, start=start):
            events.append([round(time.time() - start, 1)] + list(event))

        def subtitles(log=log, qs=qs):
            try:
                with req("/video/:/transcode/universal/subtitles?" + qs, timeout=25) as answer:
                    log("subtitles head", answer.status, answer.headers.get("Content-Type"), answer.headers.get("Transfer-Encoding"))
                    while True:
                        chunk = answer.read1(65536)
                        if not chunk:
                            break
                        text = chunk.decode("utf-8", "replace")
                        log("subtitles chunk", text.count("[Script Info]"), text.count("Dialogue:"))
                    log("subtitles end")
            except urllib.error.HTTPError as error:
                log("subtitles status", error.code)
            except OSError as error:
                log("subtitles still open", type(error).__name__)
            except http.client.IncompleteRead:
                log("subtitles cut by the stop")

        def segments():
            for index in range(4):
                for rep in (0, 1):
                    req("/video/:/transcode/universal/session/%s/%d/%d.m4s" % (session, rep, index)).read()
            log("segments 0-3 fetched")

        reader = threading.Thread(target=subtitles, daemon=True)
        if case != "nodecision":
            req("/video/:/transcode/universal/decision?" + qs).read()
            log("decision")
        if case == "race":
            def start_mpd():
                with req("/video/:/transcode/universal/start.mpd?" + qs) as answer:
                    answer.read()
                    log("start.mpd", answer.status)
            starter = threading.Thread(target=start_mpd)
            starter.start()
            time.sleep(0.3)
            reader.start()
            starter.join()
            segments()
        else:
            reader.start()
        time.sleep(6)
        sessions = json.load(req("/transcode/sessions"))["MediaContainer"].get("TranscodeSession", [])
        log("transcode sessions", [entry.get("key") == session for entry in sessions].count(True))
        if case == "late":
            with req("/video/:/transcode/universal/start.mpd?" + qs) as answer:
                answer.read()
                log("start.mpd", answer.status)
            segments()
        reader.join(timeout=20)
        try:
            req("/video/:/transcode/universal/stop?session=%s" % session).read()
        except OSError:
            pass
        reader.join(timeout=5)
        cases[case] = events

    record = {
        "_provenance": "Recorded %s by probes/record_early_subtitles.py against Plex Media Server %s, unclaimed, over "
                       "loopback with its .LocalAdminToken. The item is a generated 600 s 1080p H.264 mkv with two AC3 "
                       "tracks and two embedded SRTs, the first default and selected (rex#23's shape). Times are seconds "
                       "since the case's first request; each chunk event counts the ASS headers and Dialogue lines in it."
                       % (time.strftime("%Y-%m-%d"), identity.get("version")),
        "query": [[name, "<session>" if name == "session" else value] for name, value in query("<ratingKey>", "<session>")
                  if name != "X-Plex-Session-Identifier"],
        "cases": cases,
    }
    text = json.dumps(record, indent=1)
    if args.out:
        with open(args.out, "w") as handle:
            handle.write(text + "\n")
    print(text)


if __name__ == "__main__":
    main()
