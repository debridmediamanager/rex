#!/usr/bin/env python3
"""`REX_FEED_TOKEN`: the source API asks for a token besides a private peer, black-box.

The source API trusts a private peer, and behind a hosting panel's reverse proxy or Docker
Swarm's ingress every visitor from the internet is one: without this, anyone could register a
source there and change the library. Unset, nothing is asked, as ever.

    python3 tests/test_feed_token.py
"""
import http.client
import json
import os
import subprocess
import sys
import tempfile

from test_unclaimed_gate import ROOT, check, results, start, stop
from test_ports import free_port

TOKEN = "feed-token-STUB"
CALLS = [("GET", "/rex/sources", None), ("PUT", "/rex/sources/one", {"url": "http://127.0.0.1:9/one"}),
         ("GET", "/rex/feed/one/items", None), ("GET", "/rex/feed/one/held", None),
         ("GET", "/rex/feed/one/matches", None), ("POST", "/rex/feed/one/items", {"items": []}),
         ("DELETE", "/rex/feed/one/items", {"ids": []}), ("DELETE", "/rex/sources/one", None)]


def call(port, method, path, body=None, authorization=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    headers = {"Authorization": authorization} if authorization else {}
    try:
        conn.request(method, path, body=json.dumps(body) if body is not None else None, headers=headers)
        response = conn.getresponse()
        return response.status, response.read().decode(errors="replace")
    finally:
        conn.close()


def serve(token, *args):
    """A rex with REX_FEED_TOKEN as given, `None` without it."""
    os.environ.pop("REX_FEED_TOKEN", None)
    if token is not None:
        os.environ["REX_FEED_TOKEN"] = token
    port = free_port()
    proc, log = start(port, *(args or ("--assert-claimed",)))
    return port, proc, log


def output(log):
    log.seek(0)
    return log.read().decode(errors="replace")


def support(port):
    """The sources `rex support` finds, as the bundle it would send says."""
    with tempfile.TemporaryDirectory() as folder:
        log = os.path.join(folder, "rex.log")
        with open(log, "w") as handle:
            handle.write("x\n")
        done = subprocess.run([*RUN, "support", "--log", log, "--server", "http://127.0.0.1:%d" % port,
                               "--save", os.path.join(folder, "bundle.json.gz")],
                              capture_output=True, text=True, timeout=60)
        return done.stdout + done.stderr


RUN = [os.environ.get("REX_SERVER") or os.path.join(ROOT, "rust", "target", "release", "rex")]


def main():
    port, proc, log = serve(TOKEN)
    try:
        for method, path, body in CALLS:
            for label, authorization in (("no token", None), ("a wrong one", "Bearer feed-token-WRONG"),
                                         ("part of it", "Bearer " + TOKEN[:-1]), ("it as Basic", "Basic " + TOKEN)):
                got = call(port, method, path, body, authorization)[0]
                check("%s %s with %s is a 401" % (method, path, label), got == 401, got)
        check("none of which registered a source",
              json.loads(call(port, "GET", "/rex/sources", None, "Bearer " + TOKEN)[1]).get("size") == 0)
        for method, path, body in CALLS:
            got = call(port, method, path, body, "bearer  %s" % TOKEN)
            check("%s %s with the token is answered" % (method, path), got[0] == 200, got)
        check("nothing else asks for it", call(port, "GET", "/identity")[0] == 200
              and call(port, "GET", "/library/sections")[0] == 200)
        check("rex support lists the sources with it", "sources.txt" in support(port), support(port))
        check("the log says sources need it, and not what it is",
              "REX_FEED_TOKEN" in output(log) and TOKEN not in output(log))
    finally:
        stop(proc)
    # An unclaimed one: Docker Swarm's ingress hides a stranger's address and `Host` is their own word.
    port, proc, log = serve(TOKEN, "--no-state")
    try:
        status, page = call(port, "GET", "/web/index.html")
        check("claim instructions include the required bearer header without its value",
              status == 200 and 'Authorization: Bearer $REX_FEED_TOKEN' in page and TOKEN not in page)
        for label, authorization, wanted in (("without the token", None, 401), ("with a wrong one", "Bearer x", 401),
                                             ("with it", "Bearer " + TOKEN, 400)):
            got = call(port, "POST", "/myplex/claim", None, authorization)[0]
            check("a claim by hand %s is a %d" % (label, wanted), got == wanted, got)
        check("nor is rex's claim state read without it", call(port, "GET", "/rex/claim")[0] == 401
              and call(port, "GET", "/rex/claim", None, "Bearer " + TOKEN)[0] == 200)
    finally:
        stop(proc)
    for label, token in (("unset", None), ("blank", "  ")):
        port, proc, log = serve(token)
        try:
            for method, path, body in CALLS:
                got = call(port, method, path, body)
                check("%s, %s %s needs none" % (label, method, path), got[0] == 200, got)
        finally:
            stop(proc)
    os.environ.pop("REX_FEED_TOKEN", None)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
