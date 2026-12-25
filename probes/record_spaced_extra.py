#!/usr/bin/env python3
"""Record how a real PMS reads an `X-Plex-Client-Profile-Extra` whose directives reach it joined
by a `+` it left unencoded, by an encoded one and by an encoded space.

Asks a disposable, offline, unclaimed PMS over its own loopback, for one H.264/AAC film that must
be converted, with the Plex Cast receiver's captured Extra. Writes
tests/fixtures/decisions/spaced_extra_s1436.json:

    python3 probes/record_spaced_extra.py --ssh <docker host> --container <name> --item 1
"""
import argparse
import json
import os
import shlex
import subprocess
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
DECISIONS = os.path.join(HERE, "..", "tests", "fixtures", "decisions")


def ask(host, container, urls):
    script = "; echo; ".join("curl -s -m 20 -H 'Accept: application/json' %s" % shlex.quote(url) for url in urls)
    remote = " ".join(shlex.quote(arg) for arg in ["docker", "exec", container, "sh", "-c", script])
    return [json.loads(line) for line in subprocess.check_output(["ssh", host, remote], text=True).splitlines() if line.strip()]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--ssh", required=True)
    parser.add_argument("--container", required=True)
    parser.add_argument("--item", default="1")
    args = parser.parse_args()
    base = "http://127.0.0.1:32400"
    extra = json.load(open(os.path.join(DECISIONS, "chromecast_cast_extra.json")))["extra"].split("+")
    joins = {"plus": "+", "encoded plus": "%2B", "encoded space": "%20", "first directive only": None}
    urls, asked = [base + "/identity"], []
    for profile in ("Generic",):
        for label, join in joins.items():
            query = {"path": "/library/metadata/" + args.item, "mediaIndex": "0", "partIndex": "0", "protocol": "http",
                     "directPlay": "0", "directStream": "1", "fastSeek": "1", "videoQuality": "60", "videoResolution": "640x360",
                     "maxVideoBitrate": "1000", # One session each: PMS answers a second decision of the same one from the first.
                     "X-Plex-Client-Identifier": "rex-extra-%d" % len(asked), "session": "rex-extra-%d" % len(asked), "X-Plex-Product": "Plex Cast",
                     "X-Plex-Platform": "Generic"}
            query["X-Plex-Client-Profile-Name"] = profile
            directives = [urllib.parse.quote(directive, safe="") for directive in extra]
            raw = directives[0] if join is None else join.join(directives)
            asked.append({"profile": profile, "joined_by": label})
            urls.append(base + "/video/:/transcode/universal/decision?" + urllib.parse.urlencode(query) + "&X-Plex-Client-Profile-Extra=" + raw)
    identity, *answers = ask(args.ssh, args.container, urls)
    for row, answer in zip(asked, answers):
        container = answer["MediaContainer"]
        media = (container.get("Metadata") or [{}])[0].get("Media", [{}])[0]
        row.update({"generalDecisionCode": container.get("generalDecisionCode"), "transcodeDecisionCode": container.get("transcodeDecisionCode"),
                    "transcodeDecisionText": container.get("transcodeDecisionText"),
                    "Media": {key: media.get(key) for key in ("protocol", "container", "videoCodec", "audioCodec")}})
        print(row)
    json.dump({"_provenance": "PMS %s, offline and unclaimed, recorded by probes/record_spaced_extra.py with chromecast_cast_extra.json" % identity["MediaContainer"]["version"], "rows": asked},
              open(os.path.join(DECISIONS, "spaced_extra_s1436.json"), "w"), indent=1)


if __name__ == "__main__":
    main()
