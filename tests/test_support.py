#!/usr/bin/env python3
"""`rex support` sends a redacted bundle and prints a support code, black-box.

A support thread is public, so a person posts the code `rex support` prints, never rex.log:
the log is redacted again with today's rules (a log an older build wrote keeps its tokens),
the running rex is asked what its sources are, and each source is checked from this
machine, then all of it goes to the support server as rex-android and zurg send theirs
(support-logs' contract: gzipped JSON POSTed to /v1/bundles, 201 with the code). Here the
support server is a local stub (`REX_SUPPORT_URL`), the log is
`tests/fixtures/support/log_lines.json`'s lines (real rex log lines, their secrets swapped for
fakes) and rex is a test server with two sources: one this machine reaches, one it cannot.

    python3 tests/test_support.py
"""
import gzip
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import urllib.request

from server_command import server_command, register_source
from startup_wait import poll_until
from test_ports import free_port

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
FIXTURE = json.load(open(os.path.join(HERE, "fixtures", "support", "log_lines.json")))
CASES = FIXTURE["real"] + FIXTURE["synthetic"]
LOG = "\n".join([case["line"] for case in CASES] + [block["text"] for block in FIXTURE["blocks"]]) + "\n"
SECRETS = sorted({secret for case in CASES + FIXTURE["blocks"] for secret in case["secrets"]})
SOURCE_PASSWORD = "FAKEsourcePASSWORD859"
REX = server_command("--no-state")[:-1]
results = []


def check(name, ok, detail=""):
    results.append(bool(ok))
    print("%s %s%s" % ("PASS" if ok else "FAIL", name, "" if ok else "  -- %s" % (str(detail)[:1500],)))


class Stub(http.server.BaseHTTPRequestHandler):
    """logs.debridmediamanager.com as its README describes it."""
    received = []
    answer = (201, {"code": "K7QM3XPD", "display": "K7QM-3XPD", "expires_at": "2026-11-18T10:00:02Z", "ttl_days": 7})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        Stub.received.append((self.path, dict(self.headers), body))
        status, answer = Stub.answer
        payload = json.dumps(answer).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_HEAD(self):
        # A source's url answering at all, as the guides' `curl -I` reads it: 401 is fine.
        self.send_response(401)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


def support(args, cwd, env, stdin=None):
    return subprocess.run(REX + ["support"] + args, cwd=cwd, env=env, input=stdin, capture_output=True,
                          timeout=120)


def bundle_of(body):
    return json.loads(gzip.decompress(body))


def leaks(text):
    return [secret for secret in SECRETS + [SOURCE_PASSWORD] if secret in text]


def main():
    stub_port = free_port()
    stub = http.server.ThreadingHTTPServer(("127.0.0.1", stub_port), Stub)
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    closed = free_port()

    port = free_port()
    work = tempfile.mkdtemp(prefix="rex-support-")
    server_log = open(os.path.join(work, "server.log"), "ab")
    env = dict(os.environ, REX_PLEXTV_URL="http://127.0.0.1:9")
    server = subprocess.Popen(
        server_command("--port", port, "--catalog", os.path.join(HERE, "catalog_ui.json"), "--assert-claimed",
                       "--gdm", "off", root=ROOT),
        cwd=work, env=env, stdout=server_log, stderr=subprocess.STDOUT)
    try:
        def ready():
            try:
                urllib.request.urlopen("http://127.0.0.1:%d/identity" % port, timeout=2)
                return True
            except Exception:
                return False
        poll_until(ready, 40)
        check("a source this machine cannot reach registers", register_source(port, "far", {
            "url": "http://127.0.0.1:%d/dav" % closed, "user": "someone", "password": SOURCE_PASSWORD}) == 200)
        check("a source this machine reaches registers", register_source(port, "near", {
            "url": "http://127.0.0.1:%d/files" % stub_port, "bearer": SOURCE_PASSWORD}) == 200)

        run_env = dict(os.environ, REX_SUPPORT_URL="http://127.0.0.1:%d" % stub_port)
        server_url = "http://127.0.0.1:%d" % port
        logs = os.path.join(work, "logs")
        os.makedirs(logs)
        log_path = os.path.join(logs, "rex.log")
        with open(log_path, "w") as handle:
            handle.write(LOG)
        check("the fixture's log carries every secret before", not [s for s in SECRETS if s not in LOG], SECRETS)

        # 1. Sent: the code printed, the contract's request, nothing secret in it.
        Stub.received.clear()
        done = support(["--log", log_path, "--server", server_url], work, run_env)
        out = done.stdout.decode()
        check("it exits 0 and prints the code", done.returncode == 0 and "Support code: K7QM-3XPD" in out,
              (done.returncode, out, done.stderr.decode()))
        check("one upload", len(Stub.received) == 1, len(Stub.received))
        path, headers, body = Stub.received[0]
        lower = {name.lower(): value for name, value in headers.items()}
        check("POST /v1/bundles, gzipped JSON, as the contract asks",
              path == "/v1/bundles" and lower.get("content-encoding") == "gzip"
              and lower.get("content-type") == "application/json" and body[:2] == b"\x1f\x8b", (path, headers))
        check("named rex with its version", lower.get("x-support-app") == "rex" and lower.get("x-support-version"),
              headers)
        sent = bundle_of(body)
        text = json.dumps(sent)
        check("the bundle's shape", sent.get("schema") == 1 and sent.get("app") == "rex"
              and sent.get("created_at", "").endswith("Z") and isinstance(sent.get("info"), dict), sent.get("info"))
        names = [entry["name"] for entry in sent["files"]]
        check("the log under its own name, never its folder, and the sources", names == ["rex.log", "sources.txt"]
              and work not in text, names)
        check("no secret is sent", not leaks(text), leaks(text))
        sent_log = sent["files"][0]["text"]
        kept = [kept for case in CASES for kept in case["kept"] if kept not in sent_log]
        check("the rest of each line is kept", not kept, kept)
        info = sent["info"]
        check("what the running rex is", info.get("Server") == server_url and info.get("Sources") == "2"
              and info.get("rex") and info.get("System"), info)
        sources = sent["files"][1]["text"]
        check("a source it cannot reach is named so", "far\n" in sources and "CANNOT reach it from this machine"
              in sources.split("near\n")[0] and "credential: basic" in sources, sources)
        check("a source it reaches answers, 401 included", "reachable from this machine (HTTP 401)" in sources
              and "credential: bearer" in sources, sources)

        # 2. From standard input, as `journalctl ... | rex support --log -` and `docker logs` send it.
        Stub.received.clear()
        done = support(["--log", "-", "--server", server_url], work, run_env, stdin=LOG.encode())
        sent = bundle_of(Stub.received[0][2]) if Stub.received else {"files": []}
        check("standard input is stdin.log, redacted", done.returncode == 0
              and [entry["name"] for entry in sent["files"]][:1] == ["stdin.log"] and not leaks(json.dumps(sent)),
              (done.returncode, done.stderr.decode()))

        # 3. rex.log in the folder it runs in, with no --log: the guides' Windows and macOS folder.
        Stub.received.clear()
        done = support(["--server", server_url], logs, run_env)
        sent = bundle_of(Stub.received[0][2]) if Stub.received else {"files": []}
        check("rex.log in this folder is taken without --log", done.returncode == 0
              and [entry["name"] for entry in sent["files"]] == ["rex.log", "sources.txt"], done.stderr.decode())

        # 4. The support server refuses (uploads off, 503): the same bundle saved to attach.
        Stub.received.clear()
        Stub.answer = (503, {"error": "uploads are paused"})
        refused = tempfile.mkdtemp(prefix="rex-support-refused-")
        done = support(["--log", log_path, "--server", server_url], refused, run_env)
        saved = os.path.join(refused, "rex-support.json.gz")
        err = done.stderr.decode()
        check("a refusal exits 2 and says why", done.returncode == 2 and "HTTP 503" in err
              and "uploads are paused" in err and "rex-support.json.gz" in err, (done.returncode, err))
        check("and saves the same redacted bundle", os.path.exists(saved)
              and not leaks(json.dumps(bundle_of(open(saved, "rb").read()))))
        Stub.answer = (201, {"code": "K7QM3XPD", "display": "K7QM-3XPD", "ttl_days": 7})

        # 5. --save writes the bundle and sends nothing.
        Stub.received.clear()
        target = os.path.join(work, "bundle.json.gz")
        done = support(["--log", log_path, "--server", server_url, "--save", target], work, run_env)
        check("--save sends nothing and writes it", done.returncode == 0 and not Stub.received
              and os.path.exists(target) and not leaks(json.dumps(bundle_of(open(target, "rb").read()))),
              done.stderr.decode())

        # 6. No rex running there: the bundle says so and still goes.
        Stub.received.clear()
        done = support(["--log", log_path, "--server", "http://127.0.0.1:%d" % closed], work, run_env)
        sent = bundle_of(Stub.received[0][2]) if Stub.received else {"info": {}}
        check("with no rex answering, the log still goes", done.returncode == 0
              and sent["info"].get("Server") == "no rex answered at 127.0.0.1:%d" % closed, sent["info"])

        # 7. Arguments.
        done = support(["--help"], work, run_env)
        check("--help prints the usage", done.returncode == 0 and b"usage: rex support" in done.stdout)
        done = support(["--bogus"], work, run_env)
        check("an unknown argument is refused", done.returncode == 2 and b"unknown argument --bogus" in done.stderr,
              done.stderr)
    finally:
        server.terminate()
        try:
            server.wait(timeout=20)
        except subprocess.TimeoutExpired:
            server.kill()
        server_log.close()
        stub.shutdown()

    print("%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
