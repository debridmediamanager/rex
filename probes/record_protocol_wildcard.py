#!/usr/bin/env python3
"""Record what plexlab's PMS decides for `protocol=*`, protocol lists and single protocols.

Asks the reference PMS on the lab host through `docker exec` on its own loopback (an unclaimed
PMS answers loopback without a token), for one of its films, as Plex for Android and as Plex Web
ask. Writes tests/fixtures/decisions/protocol_wildcard_s1434.json:

    python3 probes/record_protocol_wildcard.py --ssh <lab host> --item 1
"""
import argparse
import json
import os
import shlex
import subprocess
import urllib.parse

CLIENTS = {
    "Android": {"X-Plex-Product": "Plex for Android (Mobile)", "X-Plex-Platform": "Android"},
    "Web": {"X-Plex-Product": "Plex Web", "X-Plex-Platform": "Chrome"},
}
PROTOCOLS = ["*", " * ", "*,*", "*,hls", "hls,http", "http,hls", "dash,*", "hls", "http", "dash"]


def ask(host, container, url):
    remote = " ".join(shlex.quote(arg) for arg in ["docker", "exec", container, "curl", "-s", "-H", "Accept: application/json", url])
    return json.loads(subprocess.check_output(["ssh", host, remote]))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--ssh", required=True)
    parser.add_argument("--container", default="plexlab-plex")
    parser.add_argument("--item", default="1")
    parser.add_argument("--out", default=os.path.join(os.path.dirname(__file__), "..", "tests", "fixtures", "decisions", "protocol_wildcard_s1434.json"))
    args = parser.parse_args()
    identity = ask(args.ssh, args.container, "http://127.0.0.1:32400/identity")
    item = ask(args.ssh, args.container, "http://127.0.0.1:32400/library/metadata/" + args.item)
    media = item["MediaContainer"]["Metadata"][0]["Media"][0]
    rows = []
    for client, headers in CLIENTS.items():
        for protocol in PROTOCOLS:
            query = [("path", "/library/metadata/" + args.item), ("mediaIndex", "0"), ("partIndex", "0"),
                     ("protocol", protocol), ("directPlay", "0"), ("directStream", "1"), ("fastSeek", "1"),
                     ("videoQuality", "100"), ("videoResolution", "1280x720"), ("maxVideoBitrate", "2000"),
                     ("X-Plex-Client-Identifier", "rex-protocol-probe")] + list(headers.items())
            url = "http://127.0.0.1:32400/video/:/transcode/universal/decision?" + urllib.parse.urlencode(query)
            answer = ask(args.ssh, args.container, url)
            container = answer["MediaContainer"]
            converted = (container.get("Metadata") or [{}])[0].get("Media", [{}])[0]
            rows.append({"client": client, "protocol": protocol, "query": query,
                         "generalDecisionCode": container.get("generalDecisionCode"),
                         "transcodeDecisionCode": container.get("transcodeDecisionCode"),
                         "transcodeDecisionText": container.get("transcodeDecisionText"),
                         "Media": {key: converted.get(key) for key in ("protocol", "container", "videoCodec", "audioCodec")}})
    fixture = {
        "_provenance": "plexlab %s, %s, recorded by probes/record_protocol_wildcard.py" % (identity["MediaContainer"]["version"], "2026-12-21"),
        "item": {"Part": [{key: media["Part"][0].get(key) for key in ("container", "videoProfile")}],
                 "container": media.get("container"), "videoCodec": media.get("videoCodec"), "audioCodec": media.get("audioCodec")},
        "rows": rows,
    }
    with open(args.out, "w") as out:
        json.dump(fixture, out, indent=1)
        out.write("\n")
    for row in rows:
        print(row["client"], repr(row["protocol"]), row["transcodeDecisionCode"], row["Media"]["protocol"])


if __name__ == "__main__":
    main()
