#!/usr/bin/env python3
"""End-to-end tests for Plex agent IVA extras and /services/iva 302 playback."""
import http.client
import http.server
import json
import os
import shutil
import sys
import tempfile
import threading
import time
import urllib.parse

from test_agent_description import ITEMS, MOUNT, catalog, episode_item, movie_item
from test_feed import Bytes, Server, check, results, serve

HERE = os.path.dirname(os.path.abspath(__file__))
REFRESH = json.load(open(os.path.join(HERE, "fixtures", "refresh_s1434.json")))
FILM_R, _, SHOW_R = REFRESH["refreshes"]
FILM = "5d7768352e80df001ebde4c9"
FILM_OTHER = "5d77688123d5a3001f4ed3df"
SHOW = "5d9c086c7d06d9001ffd27aa"
FILM_META = next(e["response"] for e in FILM_R["outbound"] if e["path"] == "/library/metadata/" + FILM)
FILM_EXTRAS = next(e["response"] for e in FILM_R["outbound"] if e["path"] == "/library/metadata/" + FILM + "/extras")
SHOW_META = next(e["response"] for e in SHOW_R["outbound"] if e["path"] == "/library/metadata/" + SHOW)
SHOW_EXTRAS = json.loads(json.dumps(FILM_EXTRAS))
SHOW_EXTRAS["MediaContainer"]["Metadata"][0]["ratingKey"] = "iva-991122"
SHOW_EXTRAS["MediaContainer"]["Metadata"][0]["title"] = "Firefly Trailer"
SHOW_EXTRAS["MediaContainer"]["Metadata"][0]["primaryGuid"] = "plex://show/" + SHOW
SHOW_EXTRAS["MediaContainer"]["Metadata"][0]["Media"][0]["url"] = (
    "https://video.internetvideoarchive.net/video.mp4?customerid=112548&cmd=6&e=253370764800"
    "&fmt=4&publishedid=991122&videokbrate=750&h=firefly000000000000000000000000"
)
FILM_OTHER_META = {
    "MediaContainer": {
        "size": 1,
        "totalSize": 1,
        "Metadata": [{
            "guid": "plex://movie/" + FILM_OTHER,
            "type": "movie",
            "title": "Sintel",
            "year": 2010,
            "summary": "A wandering warrior.",
            "Guid": [{"id": "tmdb://45745"}, {"id": "imdb://tt1727587"}],
        }],
    }
}
IVA_URL = FILM_EXTRAS["MediaContainer"]["Metadata"][0]["Media"][0]["url"]
SHOW_IVA_URL = SHOW_EXTRAS["MediaContainer"]["Metadata"][0]["Media"][0]["url"]


class Agent(http.server.ThreadingHTTPServer):
    daemon_threads = True
    asked = []
    film_extras = FILM_EXTRAS
    show_extras = SHOW_EXTRAS
    other_extras = None
    show_extras_503 = False
    other_extras_503 = True
    fail_page_two = False


def make_iva_extra(idx, parent_guid="plex://movie/" + FILM):
    row = json.loads(json.dumps(FILM_EXTRAS["MediaContainer"]["Metadata"][0]))
    asset = 700000 + idx
    row["ratingKey"] = "iva-%d" % asset
    row["title"] = "Extra %d" % idx
    row["primaryGuid"] = parent_guid
    row["Media"][0]["url"] = (
        "https://video.internetvideoarchive.net/video.mp4?customerid=112548&cmd=6&e=253370764800"
        "&fmt=4&publishedid=%d&videokbrate=750&h=page%028d" % (asset, idx)
    )
    return row


class Handler(http.server.BaseHTTPRequestHandler):
    def answer(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        url = urllib.parse.urlsplit(self.path)
        self.server.asked.append((self.command, url.path, url.query))
        try:
            body = json.loads(raw.decode() or "{}") if raw else {}
        except Exception:
            body = {}

        status = 200
        found = {"MediaContainer": {"size": 0, "totalSize": 0}}
        if url.path == "/metadata.provider.plex.tv/library/metadata/matches":
            if body.get("type") == 2 or "Firefly" in str(body.get("title", "")):
                found = SHOW_META
            elif "45745" in str(body.get("guid", "")) or "Sintel" in str(body.get("title", "")):
                found = FILM_OTHER_META
            else:
                found = FILM_META
        elif url.path == "/metadata.provider.plex.tv/library/metadata/" + FILM:
            found = FILM_META
        elif url.path == "/metadata.provider.plex.tv/library/metadata/" + FILM + "/extras":
            params = urllib.parse.parse_qs(url.query)
            start = int((params.get("X-Plex-Container-Start") or [self.headers.get("X-Plex-Container-Start") or "0"])[0])
            size = int((params.get("X-Plex-Container-Size") or [self.headers.get("X-Plex-Container-Size") or "50"])[0])
            if self.server.fail_page_two and start > 0:
                status = 503
            else:
                all_rows = (self.server.film_extras.get("MediaContainer") or {}).get("Metadata") or []
                if len(all_rows) > size:
                    page_rows = all_rows[start:start + size]
                    found = {"MediaContainer": {"size": len(page_rows), "totalSize": len(all_rows), "offset": start, "Metadata": page_rows}}
                else:
                    found = self.server.film_extras
        elif url.path == "/metadata.provider.plex.tv/library/metadata/" + FILM_OTHER + "/extras":
            if self.server.other_extras_503:
                status = 503
            elif self.server.other_extras is not None:
                found = self.server.other_extras
        elif url.path == "/metadata.provider.plex.tv/library/metadata/" + SHOW:
            found = SHOW_META
        elif url.path == "/metadata.provider.plex.tv/library/metadata/" + SHOW + "/children":
            children = SHOW_META["MediaContainer"]["Metadata"][0].get("Children") or {"size": 0}
            found = {"MediaContainer": children}
        elif url.path == "/metadata.provider.plex.tv/library/metadata/" + SHOW + "/extras":
            if self.server.show_extras_503:
                status = 503
            else:
                found = self.server.show_extras
        out = json.dumps(found).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(out)

    do_GET = do_POST = do_HEAD = answer

    def log_message(self, *args):
        pass


def raw_request(port, method, path, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    conn.request(method, path, headers=headers or {})
    resp = conn.getresponse()
    body = resp.read()
    hdrs = {k.lower(): v for k, v in resp.getheaders()}
    conn.close()
    return resp.status, hdrs, body


def wait(pred, seconds=10):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if pred():
            return True
        time.sleep(0.15)
    return pred()


def main():
    agent = Agent(("127.0.0.1", 0), Handler)
    threading.Thread(target=agent.serve_forever, daemon=True).start()
    work = tempfile.mkdtemp(prefix="rex-agent-extras-")
    catalog(work)
    for name in ("plex_cache.db", "plex_cache.json"):
        path = os.path.join(work, name)
        if os.path.exists(path):
            os.remove(path)
    keys = {"REX_PLEXTV_URL": "http://127.0.0.1:%d" % agent.server_address[1]}
    server = Server(work, serve(Bytes().handler()), keys=keys)
    try:
        film_item = dict(ITEMS[0])
        status, body = server.feed("POST", "items", {"items": [film_item]})
        film_key = server.keys().get(film_item["id"])
        check("film pushed and matched", status == 200 and film_key, (status, body))
        # A push names its releases one after another off the lock; an `/extras` call each
        # there doubled the agent requests of a first push of thousands of films, and added
        # its whole timeout per release while the agent hung. They are asked on the first open.
        check("a push asks Plex's agent for no extras; the title's first open does",
              not any(path.endswith("/extras") for _, path, _ in agent.asked),
              [path for _, path, _ in agent.asked])

        status, detail_body = server.request("/library/metadata/%s?includeExtras=1" % film_key)
        movie = (detail_body.get("MediaContainer") or {}).get("Metadata", [{}])[0]
        extras_block = movie.get("Extras") or {}
        clips = extras_block.get("Metadata") or []
        check("includeExtras=1 returns the agent's IVA trailer clip",
              status == 200 and extras_block.get("size") == 1 and len(clips) == 1, extras_block)
        clip = clips[0] if clips else {}
        clip_key = clip.get("ratingKey")
        media0 = (clip.get("Media") or [{}])[0]
        part0 = (media0.get("Part") or [{}])[0]
        streams = part0.get("Stream") or []
        part_key = part0.get("key")
        check("clip carries measured PMS fields (IVA guid, premium, stream titles, languageCode eng, /services/iva key)",
              clip.get("guid") == "iva://api.internetvideoarchive.com/2.0/DataService/VideoAssets(481939)"
              and clip.get("extraType") == 1
              and clip.get("subtype") == "trailer"
              and clip.get("primaryGuid") == "plex://movie/" + FILM
              and media0.get("premium") is True
              and part_key == "/services/iva/assets/481939/video.mp4?fmt=4&bitrate=750"
              and len(streams) == 2
              and streams[0].get("displayTitle") == "SD (H.264)"
              and "selected" not in streams[0]
              and streams[1].get("languageCode") == "eng"
              and streams[1].get("displayTitle") == "English (AAC Stereo)"
              and streams[1].get("selected") is True,
              clip)
        check("parent movie carries primaryExtraKey pointing at the clip",
              movie.get("primaryExtraKey") == "/library/metadata/%s" % clip_key,
              (movie.get("primaryExtraKey"), clip_key))

        section_clips = server.rows("/library/sections/1/extras/all?extraType=1")
        item_extras = server.rows("/library/metadata/%s/extras/all" % film_key)
        check("item and section extras endpoints list the agent clip",
              [r.get("ratingKey") for r in item_extras] == [clip_key]
              and [r.get("ratingKey") for r in section_clips] == [clip_key],
              (item_extras, section_clips))

        st, hdrs, _ = raw_request(server.port, "GET", part_key + "&X-Plex-Token=" + server.token,
                                  {"Origin": "https://app.plex.tv"})
        check("GET /services/iva/assets/... answers 302 with signed IVA Location, no Content-Type, plexlab's Cache-Control, and CORS",
              st == 302 and hdrs.get("location") == IVA_URL
              and "content-type" not in hdrs
              and hdrs.get("cache-control") == "public"
              and hdrs.get("access-control-allow-origin") == "https://app.plex.tv",
              (st, hdrs))
        st_head, hdrs_head, body_head = raw_request(server.port, "HEAD", part_key + "&X-Plex-Token=" + server.token)
        check("HEAD /services/iva/assets/... answers 302 with empty body",
              st_head == 302 and hdrs_head.get("location") == IVA_URL and body_head == b"",
              (st_head, hdrs_head))
        st_404, _, _ = raw_request(server.port, "GET", "/services/iva/assets/999999/video.mp4?X-Plex-Token=" + server.token)
        check("unknown IVA asset answers 404", st_404 == 404, st_404)
        # Measured on plexlab (1.43.4, 2026-12-21): a peer off its networks with no token is 401.
        st_anon, hdrs_anon, _ = raw_request(server.port, "GET", part_key)
        check("/services/iva/assets/... with no token is refused and redirects nowhere",
              st_anon == 401 and "location" not in hdrs_anon, (st_anon, hdrs_anon))
        private = ("_url", "_ivaAsset", "_ivaFmt", "_ivaBitrate", "_agentExtra", "_extrasFetched", "_extrasFresh")
        for path in ("/library/metadata/%s?includeExtras=1" % film_key, "/library/metadata/%s/extras" % film_key):
            for accept in ("application/json", "application/xml"):
                st_wire, _, wire = raw_request(server.port, "GET", path, {"X-Plex-Token": server.token, "Accept": accept})
                text = wire.decode("utf-8", "replace")
                check("%s as %s shows no private field or agent url" % (path.split("?")[0], accept.split("/")[1]),
                      st_wire == 200 and not any(field in text for field in private) and "internetvideoarchive.net" not in text,
                      [field for field in private if field in text])

        dec_q = urllib.parse.urlencode({
            "path": "/library/metadata/%s" % clip_key,
            "mediaIndex": "0",
            "partIndex": "0",
            "protocol": "http",
            "directPlay": "1",
            "hasMDE": "1",
            "X-Plex-Platform": "Chrome",
        })
        dec_status, dec_body = server.request("/video/:/transcode/universal/decision?" + dec_q)
        mc = (dec_body.get("MediaContainer") or {}) if isinstance(dec_body, dict) else {}
        check("decision allows direct play for the IVA clip",
              dec_status == 200 and mc.get("mdeDecisionCode") == 1000, (dec_status, mc))

        local_dir = film_item["path"].rsplit("/", 1)[0]
        local_extra = dict(film_item)
        local_extra["id"] = local_dir + "/Featurette.mkv"
        local_extra["path"] = local_dir + "/Featurette.mkv"
        local_extra["file"] = MOUNT + "/" + local_dir + "/Featurette.mkv"
        local_extra["kind"] = "extra"
        local_extra["extra_type"] = "featurette"
        st_local, _ = server.feed("POST", "items", {"items": [local_extra]})
        check("source-pushed extra coexists beside agent extra",
              st_local == 200 and len(server.rows("/library/metadata/%s/extras" % film_key)) == 2,
              (st_local, server.rows("/library/metadata/%s/extras" % film_key)))

        updated_url = IVA_URL.replace("h=b58091e35edd2ef733744ec97b8bdf80", "h=refreshed00000000000000000000000")
        updated = json.loads(json.dumps(FILM_EXTRAS))
        updated["MediaContainer"]["Metadata"][0]["Media"][0]["url"] = updated_url
        agent.film_extras = updated
        server.request("/library/metadata/%s/refresh" % film_key, "PUT")
        check("refresh updates the IVA URL in place on the same clip ratingKey",
              wait(lambda: raw_request(server.port, "GET", part_key + "&X-Plex-Token=" + server.token)[1].get("location") == updated_url)
              and clip_key in [r.get("ratingKey") for r in server.rows("/library/metadata/%s/extras" % film_key)],
              raw_request(server.port, "GET", part_key + "&X-Plex-Token=" + server.token)[:2])

        agent.film_extras = {"MediaContainer": {"size": 0, "totalSize": 0}}
        server.request("/library/metadata/%s/refresh" % film_key, "PUT")
        check("refresh returning empty removes stale agent extra and preserves source extra",
              wait(lambda: len(server.rows("/library/metadata/%s/extras" % film_key)) == 1),
              server.rows("/library/metadata/%s/extras" % film_key))

        agent.film_extras = FILM_EXTRAS
        server.request("/library/metadata/%s/refresh" % film_key, "PUT")
        check("refresh restores agent extra",
              wait(lambda: len(server.rows("/library/metadata/%s/extras" % film_key)) == 2),
              server.rows("/library/metadata/%s/extras" % film_key))

        # A second release of a film whose trailer was fetched folds into it: one row, two
        # versions, and the trailer once, on the row that survives.
        bbb_v2 = movie_item("Big.Buck.Bunny.2008.2160p.WEB-DL", 10378)
        server.feed("POST", "items", {"items": [bbb_v2]})
        survivor = server.keys().get(bbb_v2["id"])
        after_fold = (server.rows("/library/metadata/%s" % survivor) or [{}])[0]
        fold_extras = server.rows("/library/metadata/%s/extras" % survivor)
        bbb_clips = [c for c in server.rows("/library/sections/1/extras/all") if c.get("primaryGuid") == "plex://movie/" + FILM]
        check("folding a second version keeps the fetched trailer once, on the survivor, with no orphan clips",
              survivor == server.keys().get(film_item["id"])
              and len(after_fold.get("Media") or []) == 2
              and len([c for c in fold_extras if c.get("extraType") == 1]) == 1
              and after_fold.get("primaryExtraKey") in [c.get("key") for c in fold_extras if c.get("extraType") == 1]
              and len(bbb_clips) == 1,
              (survivor, len(after_fold.get("Media") or []), fold_extras, after_fold.get("primaryExtraKey"), bbb_clips))
        # The same release given an edition of its own leaves for a row of its own, which owns no
        # clip of the row it left: it asks for its own trailer on its first open.
        server.feed("POST", "items", {"items": [dict(bbb_v2, edition_title="Extended")]})
        edition_key = server.keys().get(bbb_v2["id"])
        status, body = server.request("/library/metadata/%s?includeExtras=1" % edition_key)
        edition_row = ((body or {}).get("MediaContainer") or {}).get("Metadata", [{}])[0]
        edition_clips = (edition_row.get("Extras") or {}).get("Metadata") or []
        kept = server.rows("/library/metadata/%s/extras" % film_key)
        check("an edition split off a title with a trailer fetches its own, the title keeps its",
              edition_key not in (None, film_key)
              and [c.get("extraType") for c in edition_clips] == [1]
              and edition_row.get("primaryExtraKey") == edition_clips[0].get("key")
              and edition_clips[0].get("key") not in [c.get("key") for c in kept]
              and len([c for c in kept if c.get("extraType") == 1]) == 1,
              (edition_key, edition_row.get("primaryExtraKey"), edition_clips, kept))
        server.feed("DELETE", "items", {"ids": [bbb_v2["id"]]})
        # Out of the trash too, or a later match to its guid merges into it.
        server.request("/library/sections/1/emptyTrash", "PUT")
        check("the edition's row and its trailer leave with the trash",
              server.request("/library/metadata/%s" % edition_key)[0] == 404
              and not [c for c in server.rows("/library/sections/1/extras/all") if c.get("key") == edition_clips[0].get("key")],
              server.request("/library/metadata/%s" % edition_key)[0])
        st_unmatch, _ = server.request("/library/metadata/%s/unmatch" % film_key, "PUT")
        remaining = server.rows("/library/metadata/%s/extras" % film_key)
        movie_after = (server.rows("/library/metadata/%s" % film_key) or [{}])[0]
        check("unmatch removes agent extra, clears primaryExtraKey, and keeps source extra",
              st_unmatch == 200 and len(remaining) == 1 and remaining[0].get("extraType") == 10
              and not movie_after.get("primaryExtraKey"),
              (st_unmatch, remaining, movie_after.get("primaryExtraKey")))

        re_film = dict(film_item)
        re_film["id"] = "movies/Reidentify.2008/Reidentify.mkv"
        re_film["path"] = "movies/Reidentify.2008/Reidentify.mkv"
        re_film["file"] = MOUNT + "/movies/Reidentify.2008/Reidentify.mkv"
        re_film["release"] = "Reidentify.2008"
        server.feed("POST", "items", {"items": [re_film]})
        re_key = server.keys().get(re_film["id"])
        check("second film gets Big Buck Bunny trailer on initial match",
              re_key and len(server.rows("/library/metadata/%s/extras" % re_key)) == 1, re_key)
        re_film_other = dict(re_film, ids={"tmdb": "45745", "imdb": "tt1727587"})
        server.feed("POST", "items", {"items": [re_film_other]})
        re_row = (server.rows("/library/metadata/%s" % re_key) or [{}])[0]
        check("feed re-identification to a title whose /extras fails clears the old title's trailer and primaryExtraKey",
              re_row.get("guid") == "plex://movie/" + FILM_OTHER
              and not re_row.get("primaryExtraKey")
              and server.rows("/library/metadata/%s/extras" % re_key) == [],
              (re_row, server.rows("/library/metadata/%s/extras" % re_key)))

        agent.other_extras = None
        agent.other_extras_503 = True

        ep = episode_item()
        ep["ids"] = {}
        ep.pop("kind", None)
        ep.pop("season", None)
        ep.pop("episode", None)
        ep["id"] = "shows/Unmatched.Show/ep01.mkv"
        ep["path"] = "shows/Unmatched.Show/ep01.mkv"
        ep["file"] = MOUNT + "/shows/Unmatched.Show/ep01.mkv"
        ep["name"] = "Unmatched Show"
        ep["release"] = "Unmatched Show"
        st_ep, _ = server.feed("POST", "items", {"items": [ep]})
        ep_key = server.keys().get(ep["id"])
        show_key = (server.rows("/library/metadata/%s" % ep_key) or [{}])[0].get("grandparentRatingKey")
        check("unmatched show pushed", st_ep == 200 and show_key, (st_ep, show_key))

        st_cand, cand_body = server.request("/library/metadata/%s/matches?manual=1&title=Firefly" % show_key)
        check("Fix Match search offers Firefly",
              st_cand == 200 and any(r.get("guid") == "plex://show/" + SHOW
                                     for r in (cand_body.get("MediaContainer") or {}).get("SearchResult", [])),
              (st_cand, cand_body))
        match_q = urllib.parse.urlencode({"guid": "plex://show/" + SHOW, "name": "Firefly", "year": "2002"})
        st_match, _ = server.request("/library/metadata/%s/match?%s" % (show_key, match_q), "PUT")
        show_after = (server.rows("/library/metadata/%s?includeExtras=1" % show_key) or [{}])[0]
        show_clips = (show_after.get("Extras") or {}).get("Metadata") or []
        show_part_key = ((show_clips[0].get("Media") or [{}])[0].get("Part") or [{}])[0].get("key") if show_clips else None
        st_show_iva, hdrs_show_iva, _ = raw_request(server.port, "GET", (show_part_key or "") + "&X-Plex-Token=" + server.token) if show_part_key else (0, {}, b"")
        check("Fix Match of a show sets its guid and attaches its IVA trailer in one round",
              st_match == 200
              and show_after.get("guid") == "plex://show/" + SHOW
              and len(show_clips) == 1
              and show_clips[0].get("guid") == "iva://api.internetvideoarchive.com/2.0/DataService/VideoAssets(991122)"
              and st_show_iva == 302 and hdrs_show_iva.get("location") == SHOW_IVA_URL,
              (st_match, show_after.get("guid"), show_clips, st_show_iva, hdrs_show_iva))

        ep2 = episode_item()
        ep2["ids"] = {}
        ep2.pop("kind", None)
        ep2.pop("season", None)
        ep2.pop("episode", None)
        ep2["id"] = "shows/Other.Unmatched/ep02.mkv"
        ep2["path"] = "shows/Other.Unmatched/ep02.mkv"
        ep2["file"] = MOUNT + "/shows/Other.Unmatched/ep02.mkv"
        ep2["name"] = "Other Unmatched"
        ep2["release"] = "Other Unmatched"
        server.feed("POST", "items", {"items": [ep2]})
        agent.show_extras_503 = True
        ep2_moved = dict(ep2, kind="episode", season=1, episode=2, ids={"tmdb": "1437", "imdb": "tt0303461"})
        server.feed("POST", "items", {"items": [ep2_moved]})
        agent.show_extras_503 = False
        check("moving an episode to an existing show while /extras fails preserves that show's trailer",
              len(server.rows("/library/metadata/%s/extras" % show_key)) == 1,
              server.rows("/library/metadata/%s/extras" % show_key))

        match_film_q = urllib.parse.urlencode({"guid": "plex://movie/" + FILM, "name": "Big Buck Bunny", "year": "2008"})
        server.request("/library/metadata/%s/matches?manual=1&title=Big+Buck+Bunny" % film_key)
        server.request("/library/metadata/%s/match?%s" % (film_key, match_film_q), "PUT")
        sec_url2 = IVA_URL.replace("h=b58091e35edd2ef733744ec97b8bdf80", "h=force1refresh0000000000000000000")
        sec_extras = json.loads(json.dumps(FILM_EXTRAS))
        sec_extras["MediaContainer"]["Metadata"][0]["Media"][0]["url"] = sec_url2
        agent.film_extras = sec_extras
        st_sec_ref, _ = server.request("/library/sections/1/refresh?force=1")
        # Trailers stay intact immediately after force=1 (e.g. for Cinema Trailers), and next open refreshes fresh.
        check("Refresh All Metadata (force=1) keeps existing trailers until next open",
              st_sec_ref == 200 and len(server.rows("/library/sections/1/extras/all?extraType=1")) >= 1,
              (st_sec_ref, server.rows("/library/sections/1/extras/all?extraType=1")))
        st_open, open_body = server.request("/library/metadata/%s?includeExtras=1" % film_key)
        open_clips = (((open_body.get("MediaContainer") or {}).get("Metadata") or [{}])[0].get("Extras") or {}).get("Metadata") or []
        check("Refresh All Metadata (force=1) marks stale and next open fetches fresh",
              st_sec_ref == 200 and st_open == 200 and len(open_clips) == 2
              and raw_request(server.port, "GET", part_key + "&X-Plex-Token=" + server.token)[1].get("location") == sec_url2,
              (st_sec_ref, st_open, len(open_clips), raw_request(server.port, "GET", part_key + "&X-Plex-Token=" + server.token)[:2]))

        # Multi-page (>50) refresh advances X-Plex-Container-Start and preserves all clips if page 2 fails.
        fifty_one = [make_iva_extra(i) for i in range(51)]
        agent.film_extras = {"MediaContainer": {"size": 51, "totalSize": 51, "Metadata": fifty_one}}
        server.request("/library/metadata/%s/refresh" % film_key, "PUT")
        check("refresh paginates past 50 agent extras by advancing X-Plex-Container-Start",
              wait(lambda: len(server.rows("/library/metadata/%s/extras" % film_key)) == 52),
              len(server.rows("/library/metadata/%s/extras" % film_key)))
        asked_partial = len(agent.asked)
        agent.fail_page_two = True
        server.request("/library/metadata/%s/refresh" % film_key, "PUT")
        wait(lambda: any("X-Plex-Container-Start=50" in q for _, _, q in agent.asked[asked_partial:]))
        time.sleep(0.3)
        agent.fail_page_two = False
        check("partial refresh when page 2 fails rejects the incomplete answer and keeps all 51 clips",
              len(server.rows("/library/metadata/%s/extras" % film_key)) == 52,
              len(server.rows("/library/metadata/%s/extras" % film_key)))
        agent.film_extras = FILM_EXTRAS
    finally:
        server.stop()
        shutil.rmtree(work, ignore_errors=True)

    lazy_work = tempfile.mkdtemp(prefix="rex-agent-extras-lazy-")
    preexisting = [{
        "ratingKey": "500",
        "key": "/library/metadata/500",
        "guid": "plex://movie/" + FILM,
        "type": "movie",
        "title": "Big Buck Bunny",
        "librarySectionID": 1,
        "librarySectionTitle": "Movies",
        "librarySectionKey": "/library/sections/1",
        "art": "/library/metadata/500/art/1700000000",
        "thumb": "/library/metadata/500/thumb/1700000000",
    }, {
        "ratingKey": "501",
        "key": "/library/metadata/501",
        "guid": "plex://movie/" + FILM_OTHER,
        "type": "movie",
        "title": "Sintel",
        "librarySectionID": 1,
        "librarySectionTitle": "Movies",
        "librarySectionKey": "/library/sections/1",
        "art": "/library/metadata/501/art/1700000000",
        "thumb": "/library/metadata/501/thumb/1700000000",
    }]
    catalog(lazy_work, rows=preexisting, plex={})
    os.remove(os.path.join(lazy_work, "plex_cache.json"))
    lazy_keys = {"REX_PLEXTV_URL": "http://127.0.0.1:%d" % agent.server_address[1]}
    lazy_server = Server(lazy_work, serve(Bytes().handler()), keys=lazy_keys)
    try:
        asked_before = len(agent.asked)
        st_lazy, lazy_body = lazy_server.request("/library/metadata/500?includeExtras=1")
        lazy_movie = ((lazy_body.get("MediaContainer") or {}).get("Metadata") or [{}])[0]
        lazy_clips = (lazy_movie.get("Extras") or {}).get("Metadata") or []
        check("on-demand fetch returns IVA extras on the very first detail open for pre-existing titles",
              st_lazy == 200 and len(lazy_clips) == 1 and bool(lazy_movie.get("primaryExtraKey"))
              and any(p.endswith("/extras") for _, p, _ in agent.asked[asked_before:]),
              (st_lazy, lazy_movie.get("primaryExtraKey"), lazy_clips))

        asked_second = len(agent.asked)
        st_again, again_body = lazy_server.request("/library/metadata/500?includeExtras=1")
        again_clips = (((again_body.get("MediaContainer") or {}).get("Metadata") or [{}])[0].get("Extras") or {}).get("Metadata") or []
        check("second detail open serves persisted extras with zero agent calls",
              st_again == 200 and len(again_clips) == 1
              and not any(p.endswith("/extras") for _, p, _ in agent.asked[asked_second:]),
              (st_again, agent.asked[asked_second:]))

        asked_fail = len(agent.asked)
        st_fail1, fail1_body = lazy_server.request("/library/metadata/501?includeExtras=1")
        fail1_meta = (fail1_body.get("MediaContainer") or {}).get("Metadata") or []
        asked_fail2 = len(agent.asked)
        st_fail2, fail2_body = lazy_server.request("/library/metadata/501?includeExtras=1")
        fail2_meta = (fail2_body.get("MediaContainer") or {}).get("Metadata") or []
        check("when /extras fails on first open, detail still returns 200 Metadata and cools down retries",
              st_fail1 == 200 and len(fail1_meta) == 1 and fail1_meta[0].get("ratingKey") == "501"
              and any(p.endswith(FILM_OTHER + "/extras") for _, p, _ in agent.asked[asked_fail:asked_fail2])
              and st_fail2 == 200 and len(fail2_meta) == 1
              and not any(p.endswith(FILM_OTHER + "/extras") for _, p, _ in agent.asked[asked_fail2:]),
              (st_fail1, fail1_meta, st_fail2, agent.asked[asked_fail2:]))
    finally:
        lazy_server.stop()
        agent.shutdown()
        shutil.rmtree(lazy_work, ignore_errors=True)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
