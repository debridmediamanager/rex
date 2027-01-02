#!/usr/bin/env python3
"""rex's plex.tv integration, black-box, against a LOCAL stub of plex.tv.

Drives a real server process (`tests/server_command.py`) through the four things a
deployment does with plex.tv (`rust/src/runtime/plextv.rs`):

* announcing its connection URI on `--heartbeat-interval`,
* redeeming a claim token handed to `POST /myplex/claim`,
* the claimed owner's profile/feature refresh and cloud watch-state import, and
* a restart that keeps the claim (`claim_state.json` beside the catalog).

Nothing here reaches plex.tv. `REX_PLEXTV_URL` sends every plex.tv,
servers.plex.tv and scrobbles.plex.tv request to the stub below as
`<stub>/<host><path>`. The claim token, the account token and the server token are
literal placeholders; a real claim or announce from a test identity is what reset the
account's tokens on 2026-09-11, and a second server announcing a real identity rewrites
that identity's registration.

The stub's request grammar is the one rex sends and `tests/fixtures/
outbound-announce.json` recorded from a real PMS; its answers carry exactly the
attributes rex reads. The claim and registration half -- the exchange, `POST /servers.xml`,
the pubsub stream and the connectivity PUT it prompts -- is checked against
`tests/fixtures/plextv_registration_s1422.json`, a real 1.42.2 PMS claimed on the 1.42.2 reference
with its plex.tv traffic recorded: the stub replays that recording's pubsub events and its 422, and
gzips an answer whenever the request asks for gzip, as plex.tv did there.

    python3 tests/test_plextv.py

The remote-playback consumer regression executes `fixtures/plex_web_remote_gate.cjs` with
Node.js (`REX_NODE` overrides `node`), which runs Plex Web's gate fetched from app.plex.tv at test
time (cached in the temp directory, checked against the recorded SHA-256s; skipped offline).
The fixture exports a synchronous function taking {ownerFeatures: string[],
viewerHasSubscription: false, isLocal: false} and returning whether playback is
allowed. It executes Plex Web's shipped gate unmodified, with dependency adapters
only; plex_web_remote_gate.json records source URL, version, SHA-256 and extraction spans.
Run the same command with REX_SERVER pointing to the old and new binaries to
prove failing-before and passing-after.

`REX_TEST_PORT` picks the first of the three ports it binds (server, restarted
server, stub); otherwise the bounded test-port allocator is used.
"""
import base64
import gzip
import hashlib
import http.client
import io
import json
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from server_command import server_command
from test_ports import free_port

# The stub stamps each request it takes. Python 3.12's time.time() moves in 15.6 ms steps on
# Windows, so two requests rex sends a few ms apart stamped equal and every "after" check
# failed there; this is the wall clock with perf_counter's resolution.
_WALL_AT_START = time.time() - time.perf_counter()


def precise_time():
    return _WALL_AT_START + time.perf_counter()

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, ROOT)
sys.path.insert(0, HERE)

CATALOG = os.path.join(HERE, "catalog_ui.json")
with open(os.path.join(HERE, "fixtures", "plextv_registration_s1422.json")) as _handle:
    RECORDED = json.load(_handle)
# plex.tv's list of the tokens a claimed server lets in, as it answered for rex-e2e, and
# the 1.42.2 reference itself re-reading it for an unknown token (the 6 s window is measured there).
with open(os.path.join(HERE, "fixtures", "plextv_access_tokens_s1422.json")) as _handle:
    ACCESS = json.load(_handle)
# a real 1.43.4 PMS with two libraries publishing itself: one <Directory> per library after the
# <Server>, which plex.tv keeps as the Sections that sharing offers.
with open(os.path.join(HERE, "fixtures", "plextv_servers_xml_sections_s1434.json")) as _handle:
    SECTIONS_PUBLISH = json.load(_handle)
# the 1.42.2 reference's own PMS announcing its seventeen connections: one Connection[][uri] pair
# each, in a row.
with open(os.path.join(HERE, "fixtures", "pms_announce_connections_s1422.json")) as _handle:
    CONNECTIONS = json.load(_handle)
# plexlab's own PMS (1.43.4) renewing its registration, three times, tokens replaced.
with open(os.path.join(HERE, "fixtures", "outbound-announce.json")) as _handle:
    ANNOUNCES = json.load(_handle)["announces"]
MACHINE = "f1x7u4e0000000000000000000000000000000f1"
FRIENDLY = "rex-ui-fixture"
# Public Plex downloads response captured verbatim on 2026-10-22.
with open(os.path.join(HERE, "fixtures", "plex_downloads_2026_10_22.json")) as _handle:
    DOWNLOADS = json.load(_handle)
VERSION = DOWNLOADS["computer"]["Linux"]["version"]
VERSION_FALLBACK = VERSION
with open(os.path.join(HERE, "fixtures", "plexmeta_matches_s143.json")) as _handle:
    METADATA_HEADERS = dict(json.load(_handle)["request"]["req_headers"])
with open(os.path.join(HERE, "fixtures", "provider", "matches.json")) as _handle:
    METADATA_ANSWERS = json.load(_handle)
CLAIM_TOKEN = "claim-STUB-CLAIM-TOKEN"
# A second claim, of another account, made once plex.tv refuses the first claim's token.
NEW_CLAIM_TOKEN = "claim-STUB-RECLAIM"
NEW_SERVER_TOKEN = "SERVER-TOKEN-STUB-NEW"
NEW_ACCOUNT_TOKEN = "ACCOUNT-TOKEN-STUB-NEW"
NEW_OWNER, NEW_ACCOUNT_ID = "newowner", 43
# What plex.tv answered a claim's server token once the server's device was removed on plex.tv
# (2026-11-16, a lab account): 401 to every call but the features read, pubsub a 403.
with open(os.path.join(HERE, "fixtures", "plextv_device_removed_2026_11_16.json")) as _handle:
    REMOVED = json.load(_handle)
REUSED_CLAIM_TOKEN = "claim-STUB-REUSED"    # plex.tv answers it with the ACCOUNT token
ACCOUNT_TOKEN = "ACCOUNT-TOKEN-STUB"
SERVER_TOKEN = "SERVER-TOKEN-STUB"
DEVICE_TOKEN = "DEVICE-TOKEN-STUB-3"        # another of the owner's devices, as plex.tv lists it
DISABLED_TOKEN = "DISABLED-TOKEN-STUB"      # listed with tokenDisabled="1"
UNLISTED_TOKEN = "UNLISTED-TOKEN-STUB"
LATE_TOKEN = "LATE-TOKEN-STUB"              # listed only once the test adds it
ACCESS_WINDOW = 6
OWNER = "stubowner"
EMAIL = "owner@stub.invalid"
ACCOUNT_ID = 42
ANNOUNCE_URL = "https://rex.stub.invalid"
# A second connection (a public one, as a Funnel hostname is), announced beside the first.
ANNOUNCE_URLS = ANNOUNCE_URL + ",https://rex-public.stub.invalid:8443"
SECRET = bytes(range(32))
WATCHED_KEY, WATCHED_GUID = "1007", "plex://movie/520a1a3c2c634f2594808ee9"
UNPLAYED_KEY, UNPLAYED_GUID = "1008", "plex://movie/520a1a3c2c634f2594808ee9-fixture1008"
CLEARED_KEY, CLEARED_GUID = "1009", "plex://movie/520a1a3c2c634f2594808ee9-fixture1009"
FEATURE_UUIDS = ["0a1b2c3d-stub-feature-uuid-a", "9f8e7d6c-stub-feature-uuid-b"]

# The identity every request to plex.tv carries, in its order.
IDENTITY = [
    ("x-plex-client-identifier", MACHINE),
    ("x-plex-product", "Plex Media Server"),
    ("x-plex-version", VERSION),
    ("x-plex-platform", "Linux"),
    ("x-plex-platform-version", "6.1"),
    ("x-plex-device", "PC"),
    ("x-plex-device-name", FRIENDLY),
    ("x-plex-provides", "server"),
]

# What a real PMS sends on every claim and registration call, in its order, with
# rex's own identity values.
PMS_HEADERS = [
    ("user-agent", "PlexMediaServer/%s" % VERSION), ("accept", "*/*"),
    ("accept-encoding", "gzip"), ("x-plex-client-identifier", MACHINE),
    ("x-plex-version", VERSION), ("x-plex-provides", "server"), ("x-plex-platform", "Linux"),
    ("x-plex-product", "Plex Media Server"), ("x-plex-platform-version", "6.1"),
    ("x-plex-device-name", FRIENDLY), ("x-plex-device", "PC"), ("x-plex-model", "x86_64"),
    ("x-plex-device-vendor", "Docker"),
]


def recorded(section, method, path):
    """The recording's first exchange for a call, its machineIdentifier generalised."""
    for row in RECORDED[section]:
        if row["method"] == method and re.fullmatch(path, row["path"]):
            return row
    raise KeyError((section, method, path))


def names(headers, drop=("host", "content-length", "content-type", "connection")):
    """Header names in order, without the transport ones (as `sent` drops them)."""
    return [k.lower() for k, v in headers if k.lower() not in drop
            and (k.lower(), v) != ("accept-encoding", "identity")
            and not (k.lower() == "user-agent" and v.startswith("Python-urllib/"))]


# plex.tv's reachability verdict, as recorded; the stub sends it under the asyncIdentifier
# of the connectivity PUT that asked for it, which is the order the recording shows.
VERDICT = next(e["data"] for e in RECORDED["pubsub"]["events"] if e["data"].startswith("data:"))
UUID4 = r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}"

results = []


def on_container_network():
    """Whether the default route leaves through a veth inside a container engine's network
    (Docker, Podman or Kubernetes without host networking: its marker), as rex reads it off
    /proc/net/route and sysfs: then it announces no LAN address and sends no lanIp, since nothing
    outside that network reaches one. An LXC container's bridged veth carries the LAN's own
    address and leaves no marker (rex#22). Linux only."""
    if not (os.path.exists("/.dockerenv") or os.path.exists("/run/.containerenv")
            or os.environ.get("KUBERNETES_SERVICE_HOST") is not None):
        return False
    try:
        with open("/proc/net/route") as table:
            iface = next(line.split()[0] for line in list(table)[1:] if line.split()[1:2] == ["00000000"])
        with open("/sys/class/net/%s/ifindex" % iface) as f1, open("/sys/class/net/%s/iflink" % iface) as f2:
            return f1.read().strip() != f2.read().strip()
    except (OSError, StopIteration, IndexError):
        return False


def lan(port):
    """The LAN connection rex adds of itself after --announce-url's, as a real PMS announces its
    own addresses unasked: the address it reaches the world from, on its port; none without one,
    and none on a container network (rex's `lan_interface_address`), as CI's bridged container is."""
    if on_container_network():
        return []
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        probe.connect(("192.0.2.1", 9))
        address = probe.getsockname()[0]
    except OSError:
        return []
    finally:
        probe.close()
    return [] if address.startswith("127.") or address == "0.0.0.0" else ["http://%s:%d" % (address, port)]


def connections(uris, port):
    """The Connection[][uri] pairs an announce of `uris` sends: those, then rex's LAN one."""
    uris = uris.split(",")
    return [("Connection[][uri]", uri) for uri in uris + [u for u in lan(port) if u not in uris]]


def check(name, ok, detail=""):
    results.append(bool(ok))
    print("%s  %s%s" % ("PASS" if ok else "FAIL", name, "" if ok else "  -- " + str(detail)[:600]))


def b64url(document):
    raw = json.dumps(document, separators=(",", ":"), sort_keys=True).encode("utf-8")
    return base64.urlsafe_b64encode(raw).decode("ascii").rstrip("=")


BEARER = ".".join([
    b64url({"alg": "RS256"}),
    b64url({"aud": "stub-audience", "exp": 4102444800, "iss": "stub-issuer",
            "userId": ACCOUNT_ID}),
    base64.urlsafe_b64encode(b"stub-signature").decode("ascii").rstrip("="),
])


# -- the scrobbling credential, encrypted as plex.tv hands it out ---------------
# AES-256-CBC under PMS's MD5 key expansion (OpenSSL's EVP_BytesToKey, NID 4): the
# encrypting half of what rex decrypts, in the standard library only. It is checked
# against the public NIST AES-256 block vector, so the credential rex decrypts below
# cannot merely agree with a wrong AES of rex's own.

SBOX = bytes.fromhex(
    "637c777bf26b6fc53001672bfed7ab76ca82c97dfa5947f0add4a2af9ca472c0"
    "b7fd9326363ff7cc34a5e5f171d8311504c723c31896059a071280e2eb27b275"
    "09832c1a1b6e5aa0523bd6b329e32f8453d100ed20fcb15b6acbbe394a4c58cf"
    "d0efaafb434d338545f9027f503c9fa851a3408f929d38f5bcb6da2110fff3d2"
    "cd0c13ec5f974417c4a77e3d645d197360814fdc222a908846eeb814de5e0bdb"
    "e0323a0a4906245cc2d3ac629195e479e7c8376d8dd54ea96c56f4ea657aae08"
    "ba78252e1ca6b4c6e8dd741f4bbd8b8a703eb5664803f60e613557b986c11d9e"
    "e1f8981169d98e949b1e87e9ce5528df8ca1890dbfe6426841992d0fb054bb16")


def _gf_mul(left, right):
    value = 0
    for _ in range(8):
        if right & 1:
            value ^= left
        left = ((left << 1) ^ (0x11B if left & 0x80 else 0)) & 0xFF
        right >>= 1
    return value


def aes256_round_keys(key):
    words = [list(key[index:index + 4]) for index in range(0, 32, 4)]
    rcon = 1
    while len(words) < 60:
        index = len(words)
        word = words[-1][:]
        if index % 8 == 0:
            word = [SBOX[value] for value in word[1:] + word[:1]]
            word[0] ^= rcon
            rcon = _gf_mul(rcon, 2)
        elif index % 8 == 4:
            word = [SBOX[value] for value in word]
        words.append([words[index - 8][offset] ^ word[offset] for offset in range(4)])
    return [sum(words[index:index + 4], []) for index in range(0, 60, 4)]


def aes_encrypt_block(block, round_keys):
    def shift_rows(state):
        result = state[:]
        for row in range(1, 4):
            values = [state[row + 4 * column] for column in range(4)]
            values = values[row:] + values[:row]
            for column, value in enumerate(values):
                result[row + 4 * column] = value
        return result

    def mix_columns(state):
        matrix = ((2, 3, 1, 1), (1, 2, 3, 1), (1, 1, 2, 3), (3, 1, 1, 2))
        result = state[:]
        for column in range(4):
            source = state[4 * column:4 * column + 4]
            for row in range(4):
                result[4 * column + row] = 0
                for offset in range(4):
                    result[4 * column + row] ^= _gf_mul(matrix[row][offset], source[offset])
        return result

    state = [value ^ round_keys[0][index] for index, value in enumerate(block)]
    for round_number in range(1, 14):
        state = mix_columns(shift_rows([SBOX[value] for value in state]))
        state = [value ^ round_keys[round_number][index] for index, value in enumerate(state)]
    state = shift_rows([SBOX[value] for value in state])
    return bytes(value ^ round_keys[14][index] for index, value in enumerate(state))


def synthetic_service_token(bearer, secret):
    expanded, previous = b"", b""
    while len(expanded) < 48:
        previous = hashlib.md5(previous + secret).digest()
        expanded += previous
    round_keys, iv = aes256_round_keys(expanded[:32]), expanded[32:48]
    plaintext = bearer.encode("utf-8")
    plaintext += bytes([16 - len(plaintext) % 16]) * (16 - len(plaintext) % 16)
    ciphertext, previous = bytearray(), iv
    for index in range(0, len(plaintext), 16):
        previous = aes_encrypt_block(bytes(left ^ right for left, right in
                                           zip(plaintext[index:index + 16], previous)), round_keys)
        ciphertext.extend(previous)
    return base64.b64encode(bytes(ciphertext)).decode("ascii")


SERVICE_TOKEN = synthetic_service_token(BEARER, SECRET)


# -- the stub ----------------------------------------------------------------

class Stub(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, port):
        super().__init__(("127.0.0.1", port), StubHandler)
        self.lock = threading.Lock()
        self.records = []
        self.pages = 0
        self.late_tokens = []
        self.refuse_access = False
        # The first claimed startup deliberately holds the pubsub handler after its 200
        # headers are visible.  This makes the response/recording race deterministic: rex's
        # connectivity PUT must be stamped after `opened`.
        self.pubsub_gap = False
        self.pubsub_connectivity_seen = threading.Event()
        # A later owner read names another account id beside a broken feature table.
        self.user_id = ACCOUNT_ID
        self.broken_features = False
        self.downloads = True
        self.release_list = DOWNLOADS
        # Seconds the claim exchange takes: two claims sent at once must not both reach it.
        self.exchange_delay = 0
        # Server tokens plex.tv refuses, answered as REMOVED recorded; and a status answered
        # instead of REMOVED's 401s and 403 for SERVER_TOKEN, when one is set.
        self.refused = set()
        self.fail_status = None
        # A status pubsub alone answers the server token, as REMOVED's 403: a pubsub refused
        # while every other call with that token works.
        self.pubsub_status = None
        # How long a stream is held open after the verdict, and lines written on it meanwhile:
        # plex.tv kept a removed server's stream open and sent it REMOVED's notifyFavoritesChange.
        self.pubsub_hold = 3
        self.pubsub_lines = []
        self.pubsub_streams = 0  # the newest stream alone writes `pubsub_lines`

    def handle_error(self, request, client_address):
        # A stopped rex hangs up on its pubsub stream. socketserver printed the
        # ConnectionResetError from a daemon thread, and once that landed while the
        # interpreter was finalizing, Python aborted (exit -6) after every check had passed.
        if not isinstance(sys.exc_info()[1], ConnectionError):
            super().handle_error(request, client_address)

    def taken(self, host=None, path=None, method=None):
        with self.lock:
            return [r for r in self.records
                    if (host is None or r["host"] == host)
                    and (path is None or re.fullmatch(path, r["path"]))
                    and (method is None or r["method"] == method)]

    def clear(self):
        with self.lock:
            self.records = []


class StubHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _handle(self):
        target = urllib.parse.urlsplit(self.path)
        _, host, path = target.path.split("/", 2) if target.path.count("/") >= 2 \
            else ("", target.path.strip("/"), "")
        path = "/" + path
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        record = {
            "at": precise_time(), "method": self.command, "host": host, "path": path,
            "query": urllib.parse.parse_qsl(target.query, keep_blank_values=True),
            "headers": [(k.lower(), v) for k, v in self.headers.items()],
            "body": body,
        }
        with self.server.lock:
            self.server.records.append(record)
        if (record["method"], record["host"], record["path"]) == \
                ("PUT", "plex.tv", "/api/servers/%s/connectivity" % MACHINE):
            self.server.pubsub_connectivity_seen.set()
        refusal = self.refusal(record)
        if refusal is not None:
            status, kind, payload = refusal
            self.send_response(status)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        if (self.command, host) == ("GET", "pubsub.plex.tv"):
            return self.pubsub(path)
        status, kind, payload = self.answer(record)
        data = payload.encode("utf-8") if isinstance(payload, str) else payload
        self.send_response(status)
        self.send_header("Content-Type", kind)
        # plex.tv gzips whenever a PMS's `Accept-Encoding: gzip` asks (the recording's
        # exchange and device PUT answers both carry `content-encoding: gzip`).
        if data and "gzip" in (self.headers.get("Accept-Encoding") or ""):
            data = gzip.compress(data)
            self.send_header("Content-Encoding", "gzip")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def refusal(self, record):
        """REMOVED's answer to a call made with a token plex.tv refuses, or `fail_status` in
        place of its 401s and 403 for the server token."""
        query = dict(record["query"])
        token = query.get("X-Plex-Token") or query.get("auth_token") or dict(record["headers"]).get("x-plex-token")
        refused = token in self.server.refused
        if self.server.pubsub_status and token == SERVER_TOKEN and record["host"] == "pubsub.plex.tv":
            row = REMOVED["calls"][-1]
            return self.server.pubsub_status, row["content_type"], row["body"].encode("utf-8")
        if not refused and not (self.server.fail_status and token == SERVER_TOKEN):
            return None
        for row in REMOVED["calls"]:
            path = re.escape(row["path"]).replace(re.escape("{machine}"), MACHINE).replace(re.escape("{account}"), r"\d+")
            if (row["host"], row["method"]) == (record["host"], record["method"]) and re.fullmatch(path, record["path"]):
                status = row["status"] if refused or row["status"] < 400 else self.server.fail_status
                return status, row["content_type"] or "text/plain", row["body"].encode("utf-8")
        return None

    def pubsub(self, path):
        """The recorded event stream: plex.tv's comment, then -- once the server has asked
        for a reachability check -- its notifyConnectivity verdict under that request's
        asyncIdentifier, then a keepalive, until the stub ends it (the server resubscribes)."""
        if path not in ["/sub/eventsource/%d/%s" % (account, MACHINE) for account in (ACCOUNT_ID, NEW_ACCOUNT_ID)]:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.close_connection = True
        self.send_response(200)
        for name, value in RECORDED["pubsub"]["response"]["headers"]:
            if name.lower() in ("content-type", "cache-control", "expires"):
                self.send_header(name, value)
        self.send_header("Connection", "close")
        opened = precise_time()  # compared with the requests' own `at`
        self.end_headers()
        if self.server.pubsub_gap:
            self.server.pubsub_connectivity_seen.wait(5)
        self.wfile.write(RECORDED["pubsub"]["events"][0]["data"].encode("utf-8"))
        self.wfile.flush()
        asked = None
        while asked is None and precise_time() - opened < 5:
            time.sleep(0.1)
            asked = next((r for r in self.server.taken("plex.tv", "/api/servers/.*/connectivity", "PUT")
                          if r["at"] >= opened), None)
        if asked is not None:
            verdict = re.sub(r'asyncIdentifier="[^"]*"', 'asyncIdentifier="%s"'
                             % dict(asked["query"]).get("asyncIdentifier"), VERDICT)
            self.wfile.write(verdict.encode("utf-8") + b": -1\n")
            self.wfile.flush()
        held = beat = precise_time()
        keepalive = REMOVED["pubsub_after_removal"]["keepalive"]
        with self.server.lock:
            self.server.pubsub_streams += 1
            stream = self.server.pubsub_streams
        while precise_time() - held < self.server.pubsub_hold and stream == self.server.pubsub_streams:
            with self.server.lock:
                lines, self.server.pubsub_lines = self.server.pubsub_lines, []
            if precise_time() - beat >= keepalive["every_s"]:
                beat = precise_time()
                lines.append(keepalive["data"])
            for line in lines:
                self.wfile.write(line.encode("utf-8"))
                self.wfile.flush()
            time.sleep(0.1)

    do_GET = do_PUT = do_POST = do_DELETE = _handle

    def answer(self, record):
        method, host, path = record["method"], record["host"], record["path"]
        query = dict(record["query"])
        xml = "application/xml"
        if host == AGENT:
            body = json.loads(record["body"]) if record["body"] else None
            for entry in METADATA_ANSWERS:
                if (method, path, body) == (entry["method"], entry["path"], entry["body"]):
                    return 200, "application/json", json.dumps(entry["response"])
            return 200, "application/json", '{"MediaContainer":{"Metadata":[]}}'
        if (method, host, path) == ("POST", "plex.tv", "/api/claim/exchange"):
            time.sleep(self.server.exchange_delay)
            if query.get("token") == NEW_CLAIM_TOKEN:
                return 200, xml, ('<?xml version="1.0" encoding="UTF-8"?>\n<user id="%d" '
                                  'username="%s" email="new@stub.invalid" authToken="%s"/>\n'
                                  % (NEW_ACCOUNT_ID, NEW_OWNER, NEW_SERVER_TOKEN))
            if query.get("token") == REUSED_CLAIM_TOKEN:
                return 200, xml, ('<?xml version="1.0" encoding="UTF-8"?>\n<user id="%d" '
                                  'username="%s" email="%s" authToken="%s"/>\n'
                                  % (ACCOUNT_ID, OWNER, EMAIL, ACCOUNT_TOKEN))
            if query.get("token") != CLAIM_TOKEN:
                return 401, xml, "<errors><error code=\"1001\" message=\"stub\"/></errors>"
            return 200, xml, ('<?xml version="1.0" encoding="UTF-8"?>\n<user id="%d" '
                              'username="%s" email="%s" authToken="%s"/>\n'
                              % (ACCOUNT_ID, OWNER, EMAIL, SERVER_TOKEN))
        if method == "PUT" and host == "plex.tv" and path == "/api/servers/%s/connectivity" % MACHINE:
            return 200, xml, ""
        if (method, host, path) == ("GET", "plex.tv", "/api/v2/server/access_tokens"):
            # The recorded answer with the stub's tokens in it, plus a disabled row and any
            # token the test has started listing; anything but the server token is a 401.
            if self.server.refuse_access:
                return 503, "text/plain", "stub: plex.tv is down"
            if query.get("auth_token") == NEW_SERVER_TOKEN:
                row = '<token type="device" device="stub" token="%s" owned="1" createdAt="2026-11-16 00:00:00 UTC"/>\n'
                return 200, xml, '<?xml version="1.0" encoding="UTF-8"?>\n<tokens>\n%s</tokens>\n' % "".join(
                    row % t for t in (NEW_SERVER_TOKEN, NEW_ACCOUNT_TOKEN))
            if query.get("auth_token") != SERVER_TOKEN:
                return ACCESS["bad_auth_answer"]["status"], xml, ACCESS["bad_auth_answer"]["body"]
            body = ACCESS["response"]["body"].replace("SERVER-TOKEN", SERVER_TOKEN) \
                .replace("ACCOUNT-TOKEN", ACCOUNT_TOKEN).replace("DEVICE-TOKEN-", "DEVICE-TOKEN-STUB-")
            row = ('<token type="device" device="stub" token="%s" tokenDisabled="%s" owned="1" '
                   'createdAt="2026-10-10 00:00:00 UTC"/>\n')
            with self.server.lock:
                extra = [row % (DISABLED_TOKEN, 1)] + [row % (t, 0) for t in self.server.late_tokens]
            return ACCESS["response"]["status"], xml, body.replace("</tokens>", "".join(extra) + "</tokens>")
        if (method, host, path) == ("GET", "plex.tv", "/api/downloads/5.json"):
            if not self.server.downloads:
                return 404, "text/plain", "stub: no release list"
            return 200, "application/json", json.dumps(self.server.release_list)
        if (method, host, path) == ("POST", "plex.tv", "/servers.xml"):
            # 422 every time, to a real PMS too -- and the server record is written anyway.
            return recorded("claim", "POST", "/servers.xml")["status"], xml, ""
        if (method, host, path) == ("GET", "servers.plex.tv", "/api/v2/user"):
            return 200, xml, ('<?xml version="1.0" encoding="UTF-8"?>\n<user id="%d" '
                              'username="%s" email="%s"/>\n' % (self.server.user_id, OWNER, EMAIL))
        if (method, host, path) == ("GET", "servers.plex.tv", "/api/v2/features"):
            if self.server.broken_features:
                return 200, xml, "<broken"
            return 200, xml, ('<?xml version="1.0" encoding="UTF-8"?>\n<features>'
                              '<feature id="stub-b" uuid="%s"/><feature id="stub-a" uuid="%s"/>'
                              '<feature id="named-only"/></features>\n'
                              % (FEATURE_UUIDS[1], FEATURE_UUIDS[0]))
        if method == "PUT" and host == "servers.plex.tv" and path == "/devices/%s" % MACHINE:
            return 200, xml, ('<?xml version="1.0" encoding="UTF-8"?>\n<device '
                              'clientIdentifier="%s" name="%s"/>\n' % (MACHINE, FRIENDLY))
        if (method, host, path) == ("GET", "plex.tv", "/api/v2/resources"):
            return 200, "application/json", json.dumps(
                [{"name": FRIENDLY, "provides": "server", "clientIdentifier": MACHINE}])
        if (method, host, path) == ("GET", "servers.plex.tv",
                                    "/api/v2/server/users/%d/view_state_sync" % ACCOUNT_ID):
            return 200, "application/json", json.dumps(
                {"consent": True, "updatedAt": "2026-09-17T00:00:00Z",
                 "deletionRequestedAt": None})
        if (method, host, path) == ("GET", "servers.plex.tv", "/api/v2/server/users/services"):
            return 200, xml, ('<users><user id="%d"><services>'
                              '<service identifier="metadata" status="online" token="ignored"/>'
                              '<service identifier="scrobbling" status="online" secret="" '
                              'token="%s"/></services></user></users>'
                              % (ACCOUNT_ID, SERVICE_TOKEN))
        if (method, host, path) == ("GET", "scrobbles.plex.tv", "/state/%d" % ACCOUNT_ID):
            with self.server.lock:
                self.server.pages += 1
                first = self.server.pages == 1
            items = [
                {"guid": WATCHED_GUID, "viewState": "complete", "viewedAt": 1789591000123,
                 "rating": 8, "ratedAt": 1789591000456},
                {"guid": UNPLAYED_GUID, "viewState": "unplayed", "viewedAt": 1789591000789},
                {"guid": CLEARED_GUID, "viewState": "unplayed", "viewedAt": 1789591000999,
                 "rating": -1, "ratedAt": 1789591000999},
                {"guid": "plex://movie/not-held-here", "viewState": "complete",
                 "viewedAt": 1789591000999},
            ] if first else []
            return 200, "application/json", json.dumps(
                {"items": items, "pageInfo": {"hasNextPage": False,
                                              "endCursor": "opaque-cursor-%d" % (1 if first else 2)}})
        if (method, host, path) == ("POST", "scrobbles.plex.tv", "/state"):
            # The symmetric write of the state read (#515): accept and record it.
            return 201, "text/plain", "Created"
        return 404, "text/plain", "stub: no such route"


# -- the server under test -----------------------------------------------------

LIVE = []


class Instance:
    def __init__(self, directory, port, stub_port, extra=(), announce=ANNOUNCE_URL, plex_token=ACCOUNT_TOKEN, env_extra=None):
        """`announce=None` starts it without --announce-url, `plex_token=None` without PLEX_TOKEN."""
        LIVE.append(self)
        self.port = port
        catalog = os.path.join(directory, "catalog.json")
        command = server_command("--port", port, "--catalog", catalog, "--gdm", "off",
                                 *(("--announce-url", announce) if announce else ()), "--heartbeat-interval", 2,
                                 "--account-state-interval", 3600, *extra, root=ROOT)
        env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1",
                   PLEX_TOKEN=plex_token or "",
                   REX_PLEXTV_URL="http://127.0.0.1:%d" % stub_port,
                   REX_SCROBBLING_DECRYPT_SECRET_B64=base64.b64encode(SECRET).decode(),
                   REX_DIRECT_URL="off")
        for name in ("REX_STATE", "REX_TOKEN", "TMDB_KEY", "REX_METADATA_URL", "REX_METADATA_KEY"):
            env.pop(name, None)
        if not plex_token:
            env.pop("PLEX_TOKEN")
        env.update(env_extra or {})
        self.log = tempfile.TemporaryFile()
        self.proc = subprocess.Popen(command, cwd=ROOT, env=env,
                                     stdout=self.log, stderr=subprocess.STDOUT)
        for _ in range(150):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                return
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.1)
        raise SystemExit("rex did not start:\n" + self.output())

    def request(self, method, path, raw=False, token=None, product="Plex Web"):
        headers = {"Accept": "application/json", "X-Plex-Client-Identifier": "plextv-suite",
                   "X-Plex-Product": product, "X-Plex-Platform": "Chrome"}
        if token:
            headers["X-Plex-Token"] = token
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            conn.request(method, path, headers=headers)
            response = conn.getresponse()
            body = response.read()
        finally:
            conn.close()
        if raw:
            return response.status, body
        try:
            return response.status, json.loads(body) if body else None
        except ValueError:
            return response.status, body.decode(errors="replace")

    def stop(self):
        self.proc.send_signal(signal.SIGTERM)
        try:
            self.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()

    def output(self):
        self.log.seek(0)
        return self.log.read().decode(errors="replace")


def container(body):
    return (body or {}).get("MediaContainer") or {} if isinstance(body, dict) else {}


def truthy(value):
    return value in (True, 1, "1", "true")


def first_row(response):
    """The first Metadata row of a (status, body) answer, or {}."""
    return (container(response[1]).get("Metadata") or [{}])[0]


# The native client adds transport headers of its own; what
# rex SETS is what is compared, in the order it sets it.
TRANSPORT = {"host", "connection", "content-length"}


def sent(record):
    out = []
    for name, value in record["headers"]:
        if name in TRANSPORT:
            continue
        if name == "user-agent" and value.startswith("Python-urllib/"):
            continue
        if name == "accept-encoding" and value == "identity":
            continue
        if name == "content-type" and value == "application/x-www-form-urlencoded":
            continue
        out.append((name, value))
    return out


def wait_for(predicate, timeout):
    deadline = time.time() + timeout
    while time.time() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.2)
    return predicate()


def log_archive(instance, token=None):
    status, body = instance.request("GET", "/diagnostics/logs", raw=True, token=token)
    try:
        archive = zipfile.ZipFile(io.BytesIO(body))
        return status, {name: archive.read(name).decode(errors="replace")
                        for name in archive.namelist()}
    except zipfile.BadZipFile:
        return status, {}


STDERR_LINE = r"^\d\d:\d\d:\d\d %-7s %s$"
ARCHIVE_LINE = r"^[A-Z][a-z]{2} \d\d, \d{4} \d\d:\d\d:\d\d\.\d{3} \[[^\]]+\] %s - %s$"


def logged(text, level, message, pattern=STDERR_LINE):
    return re.search(pattern % (re.escape(level), message), text, re.M) is not None


def surfaces(instance, token=None):
    """A claimed server gates every one of these but /identity, so a client of it sends a
    token plex.tv lists for it (the account's own, here)."""
    return {
        "identity": instance.request("GET", "/identity", token=token),
        "root": instance.request("GET", "/", token=token),
        "account": instance.request("GET", "/myplex/account", token=token),
        "providers": instance.request("GET", "/media/providers", token=token),
        "prefs": instance.request("GET", "/:/prefs", token=token),
        "watched": instance.request("GET", "/library/metadata/%s" % WATCHED_KEY, token=token),
    }


def check_plex_pass(label, responses):
    """The local Pass claim is independent of sign-in and upstream feature refresh."""
    for name in ("root", "providers"):
        status, body = responses[name]
        info = container(body)
        check("%s %s advertises Plex Pass" % (label, name),
              status == 200 and truthy(info.get("myPlexSubscription"))
              and "pass" in info.get("ownerFeatures", "").split(","), (status, info))
    status, body = responses["account"]
    account = body.get("MyPlex", {}) if isinstance(body, dict) else {}
    check("%s /myplex/account advertises an active Plex Pass" % label,
          status == 200 and truthy(account.get("subscriptionActive"))
          and account.get("subscriptionState") == "Active"
          and "pass" in account.get("subscriptionFeatures", "").split(","), (status, account))
    check_remote_playback(label, responses)


def plex_web_gate_source():
    """Plex Web's gate module, fetched by its recorded URL and hashes: Plex's code is never checked in.
    Returns (source, None), or (None, why): only an unreachable network is a skip, so a bundle Plex
    removed or changed fails rather than quietly turning the check off."""
    span = read_json(os.path.join(HERE, "fixtures", "plex_web_remote_gate.json"))["source_spans"][0]
    # /tmp is shared on Unix, so the cache is per user there; Windows' temp dir already is.
    user = "-%d" % os.getuid() if hasattr(os, "getuid") else ""
    cache = os.path.join(tempfile.gettempdir(), "rex-plex-web" + user)
    os.makedirs(cache, mode=0o700, exist_ok=True)
    carrier = os.path.join(cache, span["carrier_sha256"] + ".js")
    try:
        data = open(carrier, "rb").read()
    except OSError:
        try:
            with urllib.request.urlopen(span["url"], timeout=60) as response:
                data = response.read()
        except urllib.error.HTTPError as error:
            return None, "app.plex.tv answered %d for %s" % (error.code, span["url"])
        except (OSError, ValueError):
            return None, None
        partial = "%s.%d" % (carrier, os.getpid())
        with open(partial, "wb") as handle:
            handle.write(data)
        os.replace(partial, carrier)
    if hashlib.sha256(data).hexdigest() != span["carrier_sha256"]:
        os.unlink(carrier)
        return None, "the bundle at %s is not the recorded one" % span["url"]
    module = data[span["source_byte_start"]:span["source_byte_end_exclusive"]]
    if hashlib.sha256(module).hexdigest() != span["module_sha256"]:
        return None, "module %s is not at its recorded byte range" % span["module"]
    return module.decode("utf-8"), None


def check_remote_playback(label, responses):
    """Run the shipped consumer with a remote, unsubscribed viewer, not a wire assertion."""
    fixture = os.path.join(HERE, "fixtures", "plex_web_remote_gate.cjs")
    gate_source, why = plex_web_gate_source()
    if gate_source is None:
        if why is None:
            print("SKIP  %s Plex Web's gate: app.plex.tv is unreachable" % label)
        else:
            check("%s fetches Plex Web's recorded gate" % label, False, why)
        return
    cases = []
    for name in ("root", "providers", "account"):
        status, body = responses[name]
        info = body.get("MyPlex", {}) if name == "account" else container(body)
        field = "subscriptionFeatures" if name == "account" else "ownerFeatures"
        features = info.get(field, "").split(",")
        check("%s %s supplies the shipped remote gate" % (label, name), status == 200)
        remote_features = {"remote-watch-pass", "76ddd91e-8321-4916-94b6-ded8e3727a64"}
        for advertised in (
            features,
            [value for value in features if value != "76ddd91e-8321-4916-94b6-ded8e3727a64"],
            [value for value in features if value != "remote-watch-pass"],
            [value for value in features if value not in remote_features],
        ):
            cases.append({"ownerFeatures": advertised, "viewerHasSubscription": False,
                          "isLocal": False})
    # This runner supplies inputs only. All playback decisions live in the captured
    # client fixture; in particular, keeping `pass` in the negative control must block.
    runner = (
        "const fs=require('fs');"
        "const gate=require(process.argv[1]);"
        "const cases=JSON.parse(fs.readFileSync(0,'utf8'));"
        "process.stdout.write(JSON.stringify(cases.map(input=>gate(input))));"
    )
    try:
        completed = subprocess.run(
            [os.environ.get("REX_NODE", "node"), "-e", runner, os.path.abspath(fixture)],
            env=dict(os.environ, REX_PLEX_WEB_GATE=gate_source), input=json.dumps(cases),
            text=True, capture_output=True, timeout=15, check=True)
        decisions = json.loads(completed.stdout)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        check("%s executes the captured Plex Web gate" % label, False, str(error))
        return
    check("%s captured gate returns one boolean per input" % label,
          isinstance(decisions, list) and len(decisions) == len(cases)
          and all(type(value) is bool for value in decisions), decisions)
    if not isinstance(decisions, list) or len(decisions) != len(cases):
        return
    for index, name in enumerate(("root", "providers", "account")):
        for offset, capability in enumerate(("both capabilities", "named capability", "UUID capability")):
            check("%s %s lets an unsubscribed remote viewer play with %s" %
                  (label, name, capability), decisions[4 * index + offset] is True,
                  decisions[4 * index + offset])
        check("%s %s with pass alone still blocks in Plex Web" % (label, name),
              decisions[4 * index + 3] is False, decisions[4 * index + 3])


def read_json(path):
    try:
        with open(path) as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return {}


def pref(body, name):
    for row in container(body).get("Setting") or []:
        if row.get("id") == name:
            return row.get("value")
    return None


def placeholder_identity():
    """The example catalog's all-zero machineIdentifier is every copy's: an announce or a claim
    on it would write the same plex.tv device row as every other copy's, so neither starts."""
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    directory = tempfile.mkdtemp(prefix="rex-plextv-placeholder-")
    try:
        document = json.load(open(CATALOG))
        document["machineIdentifier"] = "0" * 40
        catalog = os.path.join(directory, "catalog.json")
        json.dump(document, open(catalog, "w"))
        env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", PLEX_TOKEN=ACCOUNT_TOKEN,
                   REX_PLEXTV_URL="http://127.0.0.1:%d" % stub.server_address[1])
        for name in ("REX_STATE", "REX_TOKEN", "TMDB_KEY"):
            env.pop(name, None)
        port = free_port()
        announced = subprocess.Popen(server_command("--port", port, "--catalog", catalog, "--gdm", "off",
                                                    "--announce-url", ANNOUNCE_URL, "--heartbeat-interval", 2,
                                                    root=ROOT),
                                     cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            output, _ = announced.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            announced.kill()
            output, _ = announced.communicate()
        check("--announce-url on a placeholder machineIdentifier refuses to start, announcing nothing",
              announced.returncode not in (0, None, -9) and "placeholder" in output
              and not stub.taken("servers.plex.tv"),
              (announced.returncode, output[-400:], [r["path"] for r in stub.taken("servers.plex.tv")]))
        log = tempfile.TemporaryFile()
        proc = subprocess.Popen(server_command("--port", port, "--catalog", catalog, "--gdm", "off", root=ROOT),
                                cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            for _ in range(150):
                try:
                    socket.create_connection(("127.0.0.1", port), timeout=1).close()
                    break
                except OSError:
                    time.sleep(0.1)
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
            conn.request("POST", "/myplex/claim?token=%s" % CLAIM_TOKEN)
            status = conn.getresponse().status
            conn.close()
            check("a claim on a placeholder machineIdentifier is refused before plex.tv is asked",
                  status == 400 and not stub.taken("plex.tv", "/api/claim/exchange"), status)
        finally:
            proc.kill()
            proc.wait()
    finally:
        stub.shutdown()
        shutil.rmtree(directory, ignore_errors=True)


# Plex's metadata agent, as `REX_PLEXTV_URL` sends it to the stub, and a probed movie for a
# source to push: its media_info is zurg's own probe of a real release.
AGENT = "metadata.provider.plex.tv"
with open(os.path.join(HERE, "fixtures", "zurg", "entries.json")) as _handle:
    MEDIA_INFO = json.load(_handle)["entries"]["movie"]["entry"]["media_info"]


def push(instance, release):
    """zurg's registration, then one probed movie through the open feed, placed as a film with an
    IMDb id no cached answer names (rex names only what its source placed): with Plex's agent on,
    naming it asks the agent's matcher. Answers the push's status."""
    path = "movies/%s/%s.mkv" % (release, release)
    status = None
    for method, target, document in (
            ("PUT", "/rex/sources/zurg", {"url": "http://127.0.0.1:9/dav", "mount": "/zurg"}),
            ("POST", "/rex/feed/zurg/items", {"items": [{
                "id": path, "path": path, "file": "/zurg/" + path, "name": release, "library": "movie",
                "release": "movies/" + release, "size": 12345, "kind": "movie",
                "ids": {"imdb": "tt9%07d" % (int(hashlib.sha1(release.encode()).hexdigest()[:8], 16) % 10 ** 7)},
                "hash": hashlib.sha1(release.encode()).hexdigest(), "media_info": MEDIA_INFO}]})):
        conn = http.client.HTTPConnection("127.0.0.1", instance.port, timeout=60)
        try:
            conn.request(method, target, body=json.dumps(document),
                         headers={"Content-Type": "application/json", "Accept": "application/json"})
            response = conn.getresponse()
            answer = response.read()
            status = response.status
            try:
                rejected = json.loads(answer).get("rejected")
            except (ValueError, AttributeError):
                rejected = None
            if rejected:  # a 200 that placed nothing
                status = "rejected: %s" % rejected
        finally:
            conn.close()
    return status


def asked_with(records):
    """(token, client identifier) of each request, as plex.tv received it."""
    return [(dict(r["headers"]).get("x-plex-token") or dict(r["query"]).get("X-Plex-Token"),
             dict(r["headers"]).get("x-plex-client-identifier")) for r in records]


def metadata_identity(label, records, version, name=FRIENDLY):
    """Assert captured PMS identity fields on actual outbound HTTP requests.

    Kernel/device values vary by host; require them without copying plexlab's OS.
    """
    expected = {key: METADATA_HEADERS[key] for key in
                ("x-plex-provides", "x-plex-platform", "x-plex-product",
                 "x-plex-model", "x-plex-device-vendor", "x-plex-provider-version",
                 "accept", "content-type")}
    expected.update({"user-agent": METADATA_HEADERS["user-agent"].split("/", 1)[0] + "/" + version,
                     "x-plex-version": version, "x-plex-client-identifier": MACHINE,
                     "x-plex-device-name": name, "x-plex-token": SERVER_TOKEN})
    observed = [dict(record["headers"]) for record in records]
    check(label, observed and all(
        all(headers.get(key) == value for key, value in expected.items())
        and all(headers.get(key) for key in ("x-plex-platform-version", "x-plex-device"))
        for headers in observed), observed)


def server_token_setup():
    """Setup needs no account token (2026-10-15). A claimed server asks plex.tv with its own
    token -- the announce, the visibility check and Plex's metadata agent, each measured to
    answer it (findings, "A claimed server needs no account token") -- and PLEX_TOKEN is read
    nowhere since 2026-10-19. Each leg starts a server of its own on a fresh copy."""
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    stub_port = stub.server_address[1]
    directories = []

    def reset_stub():
        nonlocal stub, stub_port
        # A stopped client's request can still be in the old listener's backlog.
        # Separate endpoints keep it from being attributed to the next instance.
        stub.shutdown()
        stub.server_close()
        stub = Stub(free_port())
        threading.Thread(target=stub.serve_forever, daemon=True).start()
        stub_port = stub.server_address[1]

    def fresh(claimed):
        directory = tempfile.mkdtemp(prefix="rex-plextv-servertoken-")
        directories.append(directory)
        shutil.copy(CATALOG, os.path.join(directory, "catalog.json"))
        if claimed:
            # What a claim leaves beside the catalog (`claim_state.json`), the stub's token in it.
            with open(os.path.join(directory, "claim_state.json"), "w") as handle:
                json.dump({"machine": MACHINE, "token": SERVER_TOKEN, "owner": OWNER, "email": EMAIL,
                           "feature_uuids": [], "account_id": ACCOUNT_ID, "view_state_cursor": None}, handle)
        return directory

    def start(directory, **options):
        """The instance, or the output of one that would not start."""
        try:
            return Instance(directory, free_port(), stub_port, **options)
        except SystemExit as error:
            return str(error)

    def started(label, instance):
        check(label, not isinstance(instance, str), instance[-400:] if isinstance(instance, str) else "")
        return not isinstance(instance, str)

    def claim(instance):
        return instance.request("POST", "/myplex/claim?token=%s" % CLAIM_TOKEN)[0]

    def beats():
        return stub.taken("servers.plex.tv", "/devices/%s" % MACHINE, "PUT")

    def visibility():
        return stub.taken("plex.tv", "/api/v2/resources", "GET")

    def agent_after(mark, release, instance):
        push(instance, release)
        return wait_for(lambda: stub.taken(AGENT)[mark:], 15) or []

    try:
        # -- (a) claimed, no PLEX_TOKEN, --announce-url -------------------------------
        stub.clear()
        stub.downloads = False
        claimed = start(fresh(True), plex_token=None)
        if started("(a) a claimed server with --announce-url and no PLEX_TOKEN starts", claimed):
            announced = wait_for(beats, 10) or []
            check("(a) with no release list it names itself as the captured current public build",
                  announced and dict(sent(announced[0]))["x-plex-version"] == VERSION_FALLBACK
                  and dict(sent(announced[0]))["x-plex-device-vendor"] == "Docker",
                  announced and sent(announced[0]))
            announced = wait_for(lambda: len(beats()) >= 2 and visibility() and beats(), 12) or []
            check("(a) it announces with the claim's server token, on the interval",
                  len(announced) >= 2 and {token for token, _ in asked_with(announced)} == {SERVER_TOKEN},
                  asked_with(beats()))
            check("(a) and checks /api/v2/resources with that token, as this server",
                  visibility() and set(asked_with(visibility())) == {(SERVER_TOKEN, MACHINE)},
                  asked_with(visibility()))
            claimed.stop()
        stub.downloads = True

        # -- (b) unclaimed, no PLEX_TOKEN, --announce-url; then a claim at runtime ------
        reset_stub()
        waiting = start(fresh(False), plex_token=None)
        if started("(b) an unclaimed server with --announce-url and no PLEX_TOKEN starts", waiting):
            time.sleep(5)  # two heartbeat intervals and more
            check("(b) it announces nothing before its claim",
                  not beats() and not visibility(), [(r["host"], r["path"]) for r in stub.records])
            check("(b) it says once that it waits for a claim",
                  waiting.output().count("waiting for a claim") == 1, waiting.output()[-1500:])
            status = claim(waiting)
            publishes = wait_for(lambda: stub.taken("plex.tv", "/servers.xml", "POST"), 10)
            announced = wait_for(lambda: len(beats()) >= 2 and len(visibility()) >= 1 and beats(), 12) or []
            # A heartbeat tick may land before the claim's own announce; the claim's follows its
            # POST /servers.xml within the second, as the claim leg above measures it.
            check("(b) a claim made after the start announces at once, with the server token",
                  status == 200 and publishes and announced
                  and any(0 <= r["at"] - publishes[0]["at"] < 1.0 for r in announced)
                  and {token for token, _ in asked_with(announced)} == {SERVER_TOKEN},
                  (status, asked_with(beats())))
            check("(b) and the heartbeat goes on with it, checking visibility with it",
                  len(announced) >= 2 and set(asked_with(visibility())) == {(SERVER_TOKEN, MACHINE)},
                  asked_with(visibility()))
            waiting.stop()

        # -- (c) no PLEX_TOKEN: Plex's agent from a claim, at runtime and at start --------
        reset_stub()
        directory = fresh(False)
        plain = start(directory, plex_token=None, announce=None)
        if started("(c) an unclaimed server with no PLEX_TOKEN starts", plain):
            status = push(plain, "Qzxv.Wmplk.2024.1080p.WEB-DL")
            time.sleep(2)
            check("(c) unclaimed with no PLEX_TOKEN, a push asks Plex's agent nothing",
                  status == 200 and not stub.taken(AGENT), (status, asked_with(stub.taken(AGENT))))
            status = claim(plain)
            asked = agent_after(len(stub.taken(AGENT)), "Vrnkt.Plozz.2023.1080p.WEB-DL", plain)
            check("(c) a claim made at runtime turns Plex's agent on, asked with the server token",
                  status == 200 and asked and set(asked_with(asked)) == {(SERVER_TOKEN, MACHINE)},
                  (status, asked_with(asked)))
            metadata_identity("(c) runtime metadata requests carry the real PMS identity fields", asked, VERSION)
            plain.stop()
            reset_stub()
            again = start(directory, plex_token=None, announce=None)
            if started("(c) the claimed server restarts with no PLEX_TOKEN", again):
                asked = agent_after(0, "Jxqol.Brimt.2022.1080p.WEB-DL", again)
                check("(c) a claimed start with no PLEX_TOKEN asks Plex's agent with the server token",
                      asked and set(asked_with(asked)) == {(SERVER_TOKEN, MACHINE)}, asked_with(asked))
                metadata_identity("(c) metadata identity survives a claimed restart", asked, VERSION)
                again.stop()

        # -- (d) PLEX_TOKEN, unclaimed: no longer read (2026-10-19), not even by the agent --
        reset_stub()
        legacy = start(fresh(False))
        if started("(d) an unclaimed server with PLEX_TOKEN starts", legacy):
            status = push(legacy, "Plomb.Treska.2021.1080p.WEB-DL")
            time.sleep(2)
            check("(d) unclaimed, PLEX_TOKEN is not read: Plex's agent is asked nothing",
                  status == 200 and not stub.taken(AGENT), (status, asked_with(stub.taken(AGENT))))
            check("(d) unclaimed, PLEX_TOKEN is never announced with",
                  not beats() and not visibility(), asked_with(beats()))
            status = claim(legacy)
            announced = wait_for(beats, 10) or []
            check("(d) the claim announces, with the server token only",
                  status == 200 and announced and {token for token, _ in asked_with(announced)} == {SERVER_TOKEN},
                  (status, asked_with(beats())))
            asked = agent_after(len(stub.taken(AGENT)), "Gruvn.Hollet.2020.1080p.WEB-DL", legacy)
            check("(d) once claimed, Plex's agent is asked with the server token",
                  status == 200 and asked and set(asked_with(asked)) == {(SERVER_TOKEN, MACHINE)},
                  (status, asked_with(asked)))
            check("(d) PLEX_TOKEN reaches plex.tv nowhere",
                  all(token != ACCOUNT_TOKEN for token, _ in asked_with(stub.records)),
                  [(r["host"], r["path"]) for r in stub.records
                   if (dict(r["headers"]).get("x-plex-token") or dict(r["query"]).get("X-Plex-Token")) == ACCOUNT_TOKEN])
            legacy.stop()
    finally:
        for instance in LIVE:
            if instance.proc.poll() is None:
                instance.proc.kill()
                instance.proc.wait()
        stub.shutdown()
        stub.server_close()
        for directory in directories:
            shutil.rmtree(directory, ignore_errors=True)


def version_identity():
    """One live identity, including an offline restart and a refresh without restarting."""
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    directory = tempfile.mkdtemp(prefix="rex-pms-version-")
    shutil.copy(CATALOG, os.path.join(directory, "catalog.json"))
    claim_file = os.path.join(directory, "claim_state.json")
    # The previous public Linux build, measured in the registration/announce captures.
    previous = "1.43.4.10903-e5521bd8c"

    def versions(instance, expected, token=SERVER_TOKEN):
        got = {}
        for path in ("/identity", "/", "/media/providers"):
            status, body = instance.request("GET", path, token=token)
            got[path] = container(body).get("version") if status == 200 else status
        status, body = instance.request("GET", "/servers", token=token)
        own = [row for row in container(body).get("Server", []) if row.get("machineIdentifier") == MACHINE]
        got["/servers"] = own[0].get("version") if status == 200 and own else status
        _, body = instance.request("GET", "/system/library/sections", raw=True, token=token)
        framework = re.findall(rb'serverVersion="([^"]+)"', body)
        check("framework sections use the same current PMS identity",
              framework and set(framework) == {expected.encode()}, framework)
        for path in ("/", "/media/providers"):
            status, body = instance.request("GET", path, token=token, product="Plex Home Theater")
            number, build = expected.split("-", 1)
            got["Home Theater " + path] = container(body).get("version") if status == 200 else status
            check("Home Theater preserves its measured fifth component on " + path,
                  got["Home Theater " + path] == number + ".0-" + build, got)
        check("identity, root, providers and server discovery share one PMS version",
              all(got[path] == expected for path in ("/identity", "/", "/media/providers", "/servers")), got)

    try:
        with open(claim_file, "w") as handle:
            json.dump({"machine": MACHINE, "version": previous}, handle)
        stub.downloads = False
        first = Instance(directory, free_port(), stub.server_address[1],
                         extra=("--token", SERVER_TOKEN), announce=None, plex_token=None)
        versions(first, VERSION)
        check("an offline unclaimed startup uses the newer packaged release over an older cache",
              not truthy(container(first.request("GET", "/identity")[1]).get("claimed")))
        stub.downloads = True
        status, _ = first.request("POST", "/myplex/claim?token=" + CLAIM_TOKEN, token=SERVER_TOKEN)
        check("a runtime claim refreshes from the real release-list fixture", status == 200, status)
        versions(first, VERSION)
        exchanges = stub.taken("plex.tv", "/api/claim/exchange")
        check("the runtime refresh also updates outbound PMS identity headers",
              exchanges and dict(sent(exchanges[-1])).get("x-plex-version") == VERSION, exchanges)
        first.stop()
        stub.downloads = False
        second = Instance(directory, free_port(), stub.server_address[1], announce=None, plex_token=None)
        versions(second, VERSION)
        check("the refreshed version persists across an offline restart",
              read_json(claim_file).get("version") == VERSION, read_json(claim_file))
        second.stop()
        stub.downloads = True
        # Deliberately stale version metadata, using the previous captured public build.
        stub.release_list = json.loads(json.dumps(DOWNLOADS))
        stub.release_list["computer"]["Linux"]["version"] = previous
        stale = Instance(directory, free_port(), stub.server_address[1], announce=None, plex_token=None)
        versions(stale, VERSION)
        check("an older release-list response cannot downgrade the persisted identity",
              read_json(claim_file).get("version") == VERSION, read_json(claim_file))
        stale.stop()
        stub.release_list = DOWNLOADS
        os.unlink(claim_file)
        stub.downloads = True
        asserted = Instance(directory, free_port(), stub.server_address[1],
                            extra=("--assert-claimed",), announce=None, plex_token=None)
        versions(asserted, VERSION, token=None)
        asserted.stop()
    finally:
        for instance in LIVE:
            if instance.proc.poll() is None:
                instance.proc.kill()
                instance.proc.wait()
        stub.shutdown()
        shutil.rmtree(directory, ignore_errors=True)


def catalog_metadata_identity():
    """The real --relink CLI uses current identity, including offline release discovery."""
    from test_plex_guids import rows
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    try:
        for online in (False, True):
            stub.clear()
            stub.downloads = online
            with tempfile.TemporaryDirectory(prefix="rex-catalog-metadata-") as directory:
                catalog = os.path.join(directory, "catalog.json")
                with open(catalog, "w") as handle:
                    json.dump({"machineIdentifier": MACHINE, "friendlyName": FRIENDLY,
                               "sections": [], "items": rows()}, handle)
                with open(os.path.join(directory, "claim_state.json"), "w") as handle:
                    json.dump({"machine": MACHINE, "token": SERVER_TOKEN,
                               "version": METADATA_HEADERS["x-plex-version"]}, handle)
                env = dict(os.environ, REX_PLEXTV_URL="http://127.0.0.1:%d" % stub.server_address[1],
                           REX_DIRECT_URL="off")
                command = server_command(root=ROOT)
                command.remove("--no-state")  # server-only flag, not a catalog option
                result = subprocess.run(command + ["catalog", "--out", catalog, "--relink"],
                                        cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)
                label = "online" if online else "offline"
                if result.returncode:
                    raise RuntimeError((label, result.returncode, result.stdout, result.stderr))
                requests = stub.taken(AGENT)
                metadata_identity(label + " catalog metadata transport uses packaged/current PMS identity",
                                  requests, VERSION)
                check(label + " relink exercises POST matches and GET children",
                      {record["method"] for record in requests} == {"POST", "GET"}, requests)
                check(label + " catalog refresh performs no unrelated cloud operations",
                      all(record["host"] == AGENT or
                          (record["host"], record["path"]) == ("plex.tv", "/api/downloads/5.json")
                          for record in stub.records), stub.records)
                if online:
                    # Deliberately synthetic next-build release list: the real fixtures above
                    # cover today's exact identity; this detects a constructor's stale copy
                    # when the shared claim learns a newer release after construction.
                    number, build = VERSION.split("-", 1)
                    components = number.split(".")
                    components[-1] = str(int(components[-1]) + 1)
                    learned = ".".join(components) + "-" + build
                    stub.release_list = json.loads(json.dumps(DOWNLOADS))
                    stub.release_list["computer"]["Linux"]["version"] = learned
                    shutil.copy(CATALOG, catalog)
                    stub.clear()
                    runtime = Instance(directory, free_port(), stub.server_address[1],
                                       announce=None, plex_token=None)
                    try:
                        push(runtime, "Metadata.Refresh.Transport.2026")
                        requests = wait_for(lambda: stub.taken(AGENT), 15) or []
                        metadata_identity("an existing metadata transport reads the newly learned shared version",
                                          requests, learned)
                    finally:
                        runtime.stop()
    finally:
        stub.shutdown()


def signed_out():
    """`DELETE /rex/claim`: the owner signs rex out of Plex. A running rex never drops a claim, since
    its pubsub stream, heartbeat and watch sync hold the token, so it is dropped by the next start,
    which never reads it. The machineIdentifier and the library stay, and a new claim is taken."""
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    directory = tempfile.mkdtemp(prefix="rex-plextv-signout-")
    shutil.copy(CATALOG, os.path.join(directory, "catalog.json"))
    path = os.path.join(directory, "claim_state.json")
    with open(path, "w") as handle:
        json.dump({"machine": MACHINE, "token": SERVER_TOKEN, "owner": OWNER, "email": EMAIL,
                   "feature_uuids": FEATURE_UUIDS, "account_id": ACCOUNT_ID, "view_state_cursor": None,
                   "access_tokens": sorted([ACCOUNT_TOKEN, SERVER_TOKEN]), "tried_claim": "0123"}, handle)

    def start():
        return Instance(directory, free_port(), stub.server_address[1], plex_token=None)

    def claimed(instance):
        return truthy(container(instance.request("GET", "/identity")[1]).get("claimed"))

    def sections(instance, token):
        return instance.request("GET", "/library/sections", token=token)

    try:
        rex = start()
        check("a signed-in rex serves its account",
              wait_for(lambda: sections(rex, ACCOUNT_TOKEN)[0] == 200, 10) and claimed(rex))
        before = sections(rex, SERVER_TOKEN)[1]
        check("signing out needs the claim's own token: none, another and the account's are refused",
              [rex.request("DELETE", "/rex/claim", token=token)[0] for token in (None, "other", ACCOUNT_TOKEN)] == [401] * 3
              and "signed_out" not in read_json(path), read_json(path))
        status, body = rex.request("DELETE", "/rex/claim", token=SERVER_TOKEN)
        check("DELETE /rex/claim with it is taken, and kept on disk", (status, body) == (200, {"signed_out": True, "restart": True}) and read_json(path).get("signed_out") is True,
              (status, body, read_json(path)))
        check("asking twice changes nothing", rex.request("DELETE", "/rex/claim", token=SERVER_TOKEN)[0] == 200)
        check("the running rex keeps its claim", claimed(rex) and sections(rex, SERVER_TOKEN)[0] == 200)
        check("and a second claim is still refused",
              rex.request("POST", "/myplex/claim?token=%s" % CLAIM_TOKEN, token=SERVER_TOKEN)[0] == 409)
        rex.stop()

        stub.clear()
        rex = start()
        check("the next start is unclaimed", not claimed(rex), rex.output()[-1500:])
        time.sleep(3)
        check("and sends plex.tv nothing with the old token",
              not [r for r in stub.records if SERVER_TOKEN in json.dumps([r["query"], str(r.get("headers"))])],
              [(r["method"], r["path"]) for r in stub.records])
        check("the old claim's tokens open nothing",
              [sections(rex, token)[0] for token in (SERVER_TOKEN, ACCOUNT_TOKEN)] == [401] * 2)
        kept = read_json(path)
        check("claim_state.json keeps the machine and the spent code, and none of the account",
              kept.get("machine") == MACHINE and kept.get("tried_claim") == "0123" and "signed_out" not in kept
              and not any(kept.get(key) for key in ("token", "owner", "email", "account_id", "feature_uuids", "access_tokens", "access_grants")),
              kept)
        check("signing out an unclaimed rex is refused", rex.request("DELETE", "/rex/claim")[0] == 401)
        check("a new claim is taken", rex.request("POST", "/myplex/claim?token=%s" % CLAIM_TOKEN)[0] == 200 and claimed(rex))
        check("with the library it had", sections(rex, read_json(path)["token"])[1] == before)
        rex.stop()
        rex = start()
        check("and a restart keeps the new claim", claimed(rex))
        rex.stop()
    finally:
        stub.shutdown()
        shutil.rmtree(directory, ignore_errors=True)


def refused_claim():
    """plex.tv refusing the claim's server token, as it did once the server's device was removed
    on plex.tv (`fixtures/plextv_device_removed_2026_11_16.json`; a patron's rex sat claimed and
    invisible for a day on the same 401s): rex says so at its own GET /rex/claim, on a 401 alone
    and never in /identity, clears it on the next 2xx, and takes a new claim, made from its own
    networks with no token, in place of the refused one. A working claim still answers 409."""
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    stub_port = stub.server_address[1]
    directories = []
    refused_line = re.compile(r"^\d\d:\d\d:\d\d WARNING plex\.tv refused the claim's server token \(401\)", re.M)
    accepted_line = re.compile(r"^\d\d:\d\d:\d\d INFO    plex\.tv accepts the claim's server token again$", re.M)

    def fresh(claimed=True):
        directory = tempfile.mkdtemp(prefix="rex-plextv-refused-")
        directories.append(directory)
        shutil.copy(CATALOG, os.path.join(directory, "catalog.json"))
        if claimed:
            with open(os.path.join(directory, "claim_state.json"), "w") as handle:
                json.dump({"machine": MACHINE, "token": SERVER_TOKEN, "owner": OWNER, "email": EMAIL,
                           "feature_uuids": FEATURE_UUIDS, "account_id": ACCOUNT_ID, "view_state_cursor": None,
                           "access_tokens": sorted([ACCOUNT_TOKEN, SERVER_TOKEN])}, handle)
        return directory

    def ask(instance, method, path, host=None, token=None, accept="application/json"):
        headers = {"Accept": accept, "X-Plex-Client-Identifier": "plextv-suite"}
        if host:
            headers["Host"] = host
        if token:
            headers["X-Plex-Token"] = token
        conn = http.client.HTTPConnection("127.0.0.1", instance.port, timeout=15)
        try:
            conn.request(method, path, headers=headers)
            response = conn.getresponse()
            body = response.read()
        finally:
            conn.close()
        try:
            return response.status, json.loads(body) if body else None
        except ValueError:
            return response.status, body.decode(errors="replace")

    def claim_state(instance):
        return ask(instance, "GET", "/rex/claim")

    def claim_body(instance):
        body = claim_state(instance)[1]
        return body if isinstance(body, dict) else {}

    def refused_beats(token=SERVER_TOKEN):
        return [r for r in stub.taken("servers.plex.tv", "/devices/%s" % MACHINE, "PUT")
                if dict(r["query"]).get("X-Plex-Token") == token]

    def subscriptions(token, since):
        return [r for r in stub.taken("pubsub.plex.tv", None, "GET")
                if dict(r["query"]).get("X-Plex-Token") == token and r["at"] >= since]

    try:
        # -- unclaimed: nothing to refuse ---------------------------------------------
        unclaimed = Instance(fresh(False), free_port(), stub_port, plex_token=None)
        check("unclaimed: GET /rex/claim answers no claim, from rex's own networks with no token",
              claim_state(unclaimed) == (200, {"claimed": False, "refused": False, "refused_since": None, "owner": None}),
              claim_state(unclaimed))
        check("and as that JSON to a client that asks for any type (curl's */*), not as Plex XML",
              ask(unclaimed, "GET", "/rex/claim", accept="*/*")
              == (200, {"claimed": False, "refused": False, "refused_since": None, "owner": None}),
              ask(unclaimed, "GET", "/rex/claim", accept="*/*"))
        unclaimed.stop()

        # -- the device removed while rex runs: every call with the server token a 401 -----
        stub.clear()
        stub.refused = set()
        started = time.time()
        refused = Instance(fresh(), free_port(), stub_port, plex_token=None)
        check("a healthy start keeps its claim",
              wait_for(lambda: refused_beats(), 10) and claim_body(refused).get("claimed") is True, claim_state(refused))
        stub.refused = {SERVER_TOKEN}
        mark = len(refused_beats())
        wait_for(lambda: len(refused_beats()) >= mark + 3, 15)
        status, body = claim_state(refused)
        check("a 401 to the claim's server token: GET /rex/claim says the claim is refused, since when, and whose",
              status == 200 and isinstance(body, dict) and sorted(body) == ["claimed", "owner", "refused", "refused_since"]
              and body["claimed"] is True and body["refused"] is True and body["owner"] == OWNER
              and isinstance(body.get("refused_since"), int) and started - 5 <= body["refused_since"] <= time.time() + 1,
              (status, body, refused.output()[-1500:]))
        check("it is said once, as a WARNING, however many calls plex.tv refuses",
              len(refused_beats()) >= mark + 3 and len(refused_line.findall(refused.output())) == 1,
              (len(refused_beats()), refused_line.findall(refused.output())))
        status, body = refused.request("GET", "/identity")
        identity = container(body)
        check("/identity keeps a claimed PMS's shape: claimed, and nothing of rex's own",
              status == 200 and truthy(identity.get("claimed")) and not any("refus" in key.lower() for key in identity),
              (status, identity))
        check("GET /rex/claim from a Host that is not rex's address is refused",
              ask(refused, "GET", "/rex/claim", host="rex.stub.invalid")[0] == 401,
              ask(refused, "GET", "/rex/claim", host="rex.stub.invalid"))
        check("so is a new claim",
              ask(refused, "POST", "/myplex/claim?token=%s" % NEW_CLAIM_TOKEN, host="rex.stub.invalid")[0] == 401
              and not stub.taken("plex.tv", "/api/claim/exchange", "POST"),
              stub.taken("plex.tv", "/api/claim/exchange", "POST"))
        check("the refused claim's last list still lets its account in",
              refused.request("GET", "/library/sections", token=ACCOUNT_TOKEN)[0] == 200)

        # -- a new claim replaces the refused one ----------------------------------------
        stub.user_id = NEW_ACCOUNT_ID
        reclaimed_at = precise_time()
        status, _ = ask(refused, "POST", "/myplex/claim?token=%s" % NEW_CLAIM_TOKEN)
        check("a new claim, with no token from rex's own networks, replaces the refused one",
              status == 200 and [dict(r["query"]).get("token") for r in stub.taken("plex.tv", "/api/claim/exchange", "POST")]
              == [NEW_CLAIM_TOKEN], (status, refused.output()[-1500:]))
        def replaced():
            state = read_json(os.path.join(directories[-1], "claim_state.json"))
            return state if state.get("token") == NEW_SERVER_TOKEN \
                and NEW_ACCOUNT_TOKEN in state.get("access_tokens", []) else None
        kept = wait_for(replaced, 10)
        check("claim_state.json holds the new claim and its list, none of the refused one's account",
              kept and kept["owner"] == NEW_OWNER and kept["account_id"] == NEW_ACCOUNT_ID
              and ACCOUNT_TOKEN not in kept["access_tokens"],
              kept or read_json(os.path.join(directories[-1], "claim_state.json")))
        check("GET /rex/claim: claimed by the new owner, not refused",
              claim_state(refused) == (200, {"claimed": True, "refused": False, "refused_since": None, "owner": NEW_OWNER}),
              claim_state(refused))
        check("the new token announces at once",
              wait_for(lambda: refused_beats(NEW_SERVER_TOKEN), 5), refused.output()[-1500:])
        check("the refused claim's account is no longer let in; the new one's is",
              refused.request("GET", "/library/sections", token=ACCOUNT_TOKEN)[0] == 401
              and refused.request("GET", "/library/sections", token=NEW_ACCOUNT_TOKEN)[0] == 200)
        check("the claimed status holds: no second 'refused' line, no 'accepts again' for the new token",
              len(refused_line.findall(refused.output())) == 1 and not accepted_line.findall(refused.output()),
              refused.output()[-1500:])
        first = wait_for(lambda: subscriptions(NEW_SERVER_TOKEN, reclaimed_at), 17)
        time.sleep(max(0.0, reclaimed_at + 17 - precise_time()))
        check("one pubsub stream: the refused claim's loop resubscribes with the new token, none is added",
              first and len(subscriptions(NEW_SERVER_TOKEN, reclaimed_at)) == 1,
              len(subscriptions(NEW_SERVER_TOKEN, reclaimed_at)))
        check("a working claim still answers another claim 409",
              ask(refused, "POST", "/myplex/claim?token=%s" % CLAIM_TOKEN, token=NEW_SERVER_TOKEN)[0] == 409)
        check("and, with no token, the gate's 401 as before",
              ask(refused, "POST", "/myplex/claim?token=%s" % CLAIM_TOKEN)[0] == 401)
        refused.stop()

        # -- a start on a refused claim drops it, as plexlab's PMS did --------------------
        # Restarted on a removed device's claim, its first access-token read a 401, the PMS logged
        # "Token was invalid, resetting security" and answered unclaimed (REMOVED's pms_restart).
        pms = REMOVED["pms_restart"]
        stub.clear()
        stub.refused = {SERVER_TOKEN}
        stub.user_id = ACCOUNT_ID
        dropping = Instance(fresh(), free_port(), stub_port, plex_token=None)
        dropped = wait_for(lambda: claim_body(dropping).get("claimed") is False, 15)
        check("a start whose access-token read plex.tv answers 401 drops the claim",
              dropped and claim_body(dropping) == {"claimed": False, "refused": False, "refused_since": None, "owner": None},
              (claim_state(dropping), dropping.output()[-1500:]))
        status, body = dropping.request("GET", "/identity")
        check("/identity answers unclaimed, as the PMS did (claimed=\"%s\")" % pms["identity_claimed"],
              status == 200 and not truthy(container(body).get("claimed")) and not truthy(pms["identity_claimed"]),
              (status, body))
        kept = read_json(os.path.join(directories[-1], "claim_state.json"))
        check("claim_state.json keeps the machine and drops the claim's account, token and lists",
              kept.get("machine") == MACHINE and kept.get("token") is None and kept.get("owner") is None
              and kept.get("account_id") is None and kept.get("access_tokens") == [], kept)
        # The PMS's /myplex/account then said signInState "invalid"; an unclaimed rex answers that
        # path 401 to everyone (its unclaimed gate), so there is nothing to mirror.
        check("/myplex/account is refused as on any unclaimed rex",
              ask(dropping, "GET", "/myplex/account")[0] == 401, ask(dropping, "GET", "/myplex/account"))
        check("said once, in the PMS's words",
              len(re.findall(r"^\d\d:\d\d:\d\d WARNING %s" % re.escape(pms["log"]), dropping.output(), re.M)) == 1,
              dropping.output()[-1500:])
        check("and the dropped claim registers nothing: no servers.xml, no pubsub",
              not [r for r in stub.taken("plex.tv", "/servers.xml", "POST")
                   if dict(r["query"]).get("auth_token") == SERVER_TOKEN] and not subscriptions(SERVER_TOKEN, 0),
              dropping.output()[-1500:])
        stub.refused = set()
        stub.user_id = NEW_ACCOUNT_ID
        check("a new claim from rex's own networks with no token is taken",
              ask(dropping, "POST", "/myplex/claim?token=%s" % NEW_CLAIM_TOKEN)[0] == 200
              and wait_for(lambda: claim_body(dropping).get("owner") == NEW_OWNER, 10)
              and ((ask(dropping, "GET", "/myplex/account", token=NEW_SERVER_TOKEN)[1] or {}).get("MyPlex") or {}).get("signInState") == "ok",
              (claim_state(dropping), dropping.output()[-1500:]))
        dropping.stop()
        stub.user_id = ACCOUNT_ID

        # Without a 401 at the start the claim stays: a 503, or plex.tv not answering at all.
        stub.clear()
        stub.fail_status = 503
        busy = Instance(fresh(), free_port(), stub_port, plex_token=None)
        wait_for(lambda: len(refused_beats()) >= 2, 10)
        check("a start whose reads plex.tv answers 503 keeps its claim",
              len(refused_beats()) >= 2 and claim_body(busy).get("claimed") is True, claim_state(busy))
        busy.stop()
        stub.fail_status = None
        offline = Instance(fresh(), free_port(), free_port(), plex_token=None)
        time.sleep(4)
        check("so does a start with plex.tv unreachable",
              claim_body(offline).get("claimed") is True
              and read_json(os.path.join(directories[-1], "claim_state.json")).get("token") == SERVER_TOKEN,
              (claim_state(offline), offline.output()[-1500:]))
        offline.stop()

        # -- a 403 or a 5xx says nothing about the token; a 2xx clears a 401 --------------
        stub.clear()
        stub.refused = set()
        stub.fail_status = 403
        failing = Instance(fresh(), free_port(), stub_port, plex_token=None)
        wait_for(lambda: len(refused_beats()) >= 3, 15)
        check("403s to the claim's server token, its start's included, neither refuse nor drop it",
              len(refused_beats()) >= 3 and claim_body(failing).get("refused") is False
              and claim_body(failing).get("claimed") is True,
              claim_state(failing))
        stub.fail_status = 503
        mark = len(refused_beats())
        wait_for(lambda: len(refused_beats()) >= mark + 3, 15)
        check("nor do 503s",
              len(refused_beats()) >= mark + 3 and claim_body(failing).get("refused") is False
              and not refused_line.findall(failing.output()), claim_state(failing))
        stub.fail_status = None
        stub.refused = {SERVER_TOKEN}
        check("a 401 then does",
              wait_for(lambda: claim_body(failing).get("refused"), 10), failing.output()[-1500:])
        stub.refused = set()
        check("and the next call plex.tv answers clears it",
              wait_for(lambda: claim_body(failing) == {"claimed": True, "refused": False, "refused_since": None,
                                                           "owner": OWNER}, 10),
              claim_state(failing))
        check("said once, as an INFO",
              len(accepted_line.findall(failing.output())) == 1, failing.output()[-1500:])
        failing.stop()

        # -- a removed device's claim is seen within seconds, not at the next heartbeat -------
        # On 2026-11-16 the first call that could mark a removed device's claim was the 600 s
        # heartbeat, 9 min 22 s on (6 min 18 s on zen). plex.tv left the removed server's pubsub stream
        # open and sent it notifyFavoritesChange (REMOVED's pubsub_after_removal); a stream that ends
        # is answered 403. The heartbeat is an hour away here, so only those can have the claim marked.
        quiet = ("--heartbeat-interval", 3600)
        asked = r"^\d\d:\d\d:\d\d INFO    %s; asking plex\.tv whether the claim's server token still works$"
        notified = [event["data"] for event in REMOVED["pubsub_after_removal"]["events"]]

        def token_reads(since):
            return [r for r in stub.taken("plex.tv", "/api/v2/server/access_tokens", "GET")
                    if dict(r["query"]).get("auth_token") == SERVER_TOKEN and r["at"] >= since]

        stub.clear()
        stub.refused = set()
        stub.pubsub_hold = 120
        running = Instance(fresh(), free_port(), stub_port, extra=quiet, plex_token=None)
        check("a working claim with no heartbeat due: subscribed and not refused",
              wait_for(lambda: subscriptions(SERVER_TOKEN, 0), 10) and claim_body(running).get("refused") is False,
              claim_state(running))
        time.sleep(1)
        added_at = precise_time()
        with stub.lock:
            stub.pubsub_lines = list(notified)
        check("notifyFavoritesChange with the token working (another device added): plex.tv asked once, nothing marked",
              wait_for(lambda: token_reads(added_at), 15) and claim_body(running).get("refused") is False
              and len(re.findall(asked % "pubsub: notifyFavoritesChange", running.output(), re.M)) == 1,
              (token_reads(added_at), claim_state(running), running.output()[-1500:]))
        # The device removed in the gap the first check leaves: the check waits for its end.
        removed_at = precise_time()
        stub.refused = {SERVER_TOKEN}
        with stub.lock:
            stub.pubsub_lines = list(notified)
        seen = wait_for(lambda: claim_body(running).get("refused"), 90)
        took = precise_time() - removed_at
        check("the device removed while the stream stays open: refused once the minute's gap ends (%.0f s on), on the"
              " stream's own notice, not at the next heartbeat" % took,
              seen and took < 70 and len(subscriptions(SERVER_TOKEN, 0)) == 1
              and not [r for r in refused_beats() if r["at"] >= removed_at],
              (took, claim_state(running), running.output()[-1500:]))
        check("the refusal said once",
              len(refused_line.findall(running.output())) == 1, running.output()[-1500:])
        running.stop()

        # With no check in the last minute, the notice has plex.tv asked about 5 s on.
        stub.clear()
        stub.refused = set()
        running = Instance(fresh(), free_port(), stub_port, extra=quiet, plex_token=None)
        wait_for(lambda: subscriptions(SERVER_TOKEN, 0), 10)
        time.sleep(1)
        removed_at = precise_time()
        stub.refused = {SERVER_TOKEN}
        with stub.lock:
            stub.pubsub_lines = list(notified)
        seen = wait_for(lambda: claim_body(running).get("refused"), 30)
        took = precise_time() - removed_at
        check("a first notice: refused within seconds (%.0f s)" % took,
              seen and took < 15 and len(subscriptions(SERVER_TOKEN, 0)) == 1, (took, running.output()[-1500:]))
        running.stop()

        # Signing out of all devices (the account page's resetDevices) revokes the server token with
        # its device row kept: the open stream gets notifyResetToken and notifyAccountChange, and
        # nothing else came (REMOVED's pubsub_after_sign_out_everywhere; a patron's rex went dead two
        # days after one).
        stub.clear()
        stub.refused = set()
        stub.pubsub_hold = 120
        running = Instance(fresh(), free_port(), stub_port, extra=quiet, plex_token=None)
        wait_for(lambda: subscriptions(SERVER_TOKEN, 0), 10)
        time.sleep(1)
        reset_at = precise_time()
        stub.refused = {SERVER_TOKEN}
        with stub.lock:
            stub.pubsub_lines = [event["data"] for event in REMOVED["pubsub_after_sign_out_everywhere"]["events"]]
        seen = wait_for(lambda: claim_body(running).get("refused"), 30)
        took = precise_time() - reset_at
        check("signed out of all devices: refused within seconds (%.0f s), on notifyResetToken" % took,
              seen and took < 15 and len(re.findall(asked % "pubsub: notifyResetToken", running.output(), re.M)) == 1,
              (took, claim_state(running), running.output()[-1500:]))
        running.stop()

        # A stream that ends is answered 403 when rex subscribes again (the patron's log, the Cube's).
        stub.clear()
        stub.refused = set()
        stub.pubsub_hold = 3
        running = Instance(fresh(), free_port(), stub_port, extra=quiet, plex_token=None)
        wait_for(lambda: subscriptions(SERVER_TOKEN, 0), 10)
        removed_at = precise_time()
        stub.refused = {SERVER_TOKEN}
        seen = wait_for(lambda: claim_body(running).get("refused"), 40)
        took = precise_time() - removed_at
        check("a stream that ends: refused within a pubsub retry (%.0f s), by the read pubsub's 403 asked for" % took,
              seen and took < 30 and token_reads(removed_at)
              and len(re.findall(asked % "pubsub answered 403", running.output(), re.M)) == 1,
              (took, claim_state(running), running.output()[-1500:]))
        running.stop()

        # A pubsub refused with the token working: plex.tv asked once in four refusals (once a
        # minute at most), its 200 marks nothing, and the claim is kept as it was.
        stub.clear()
        stub.refused = set()
        stub.pubsub_status = 403
        started = precise_time()
        flapping = Instance(fresh(), free_port(), stub_port, extra=quiet, plex_token=None)
        wait_for(lambda: len(subscriptions(SERVER_TOKEN, started)) >= 4, 70)
        check("pubsub refused four times in a row: one access-token read beside the start's, not refused",
              len(subscriptions(SERVER_TOKEN, started)) >= 4 and len(token_reads(started)) == 2
              and claim_body(flapping) == {"claimed": True, "refused": False, "refused_since": None, "owner": OWNER},
              (len(subscriptions(SERVER_TOKEN, started)), len(token_reads(started)), claim_state(flapping)))
        check("and the claim is not exchanged or dropped",
              not stub.taken("plex.tv", "/api/claim/exchange", "POST")
              and read_json(os.path.join(directories[-1], "claim_state.json")).get("token") == SERVER_TOKEN)
        flapping.stop()
        stub.pubsub_status = None

        # A 403 to that read (a fresh token's first answer, 2026-11-16) marks nothing either.
        stub.clear()
        stub.fail_status = 403
        started = precise_time()
        doubtful = Instance(fresh(), free_port(), stub_port, extra=quiet, plex_token=None)
        wait_for(lambda: len(token_reads(started)) >= 2, 20)
        time.sleep(0.5)
        check("pubsub's 403 asks plex.tv, and the read's own 403 does not make the claim refused",
              len(token_reads(started)) >= 2 and claim_body(doubtful).get("refused") is False
              and not refused_line.findall(doubtful.output()), (len(token_reads(started)), claim_state(doubtful)))
        doubtful.stop()
        stub.fail_status = None
    finally:
        for instance in LIVE:
            if instance.proc.poll() is None:
                instance.proc.kill()
                instance.proc.wait()
        stub.shutdown()
        stub.server_close()
        for directory in directories:
            shutil.rmtree(directory, ignore_errors=True)


def main():
    base = os.environ.get("REX_TEST_PORT")
    ports = [int(base) + offset for offset in range(3)] if base else \
        [free_port(), free_port(), free_port()]
    stub = Stub(ports[2])
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    directory = tempfile.mkdtemp(prefix="rex-plextv-")
    shutil.copy(CATALOG, os.path.join(directory, "catalog.json"))
    claim_file = os.path.join(directory, "claim_state.json")
    try:
        key = bytes.fromhex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
        check("the suite's AES-256 encrypts the public NIST block vector",
              aes_encrypt_block(bytes.fromhex("6bc1bee22e409f96e93d7e117393172a"),
                                aes256_round_keys(key)).hex() == "f3eed1bdb5d2a03c064b5a7e3db181f8")
        token_only = Instance(directory, ports[0], ports[2], extra=("--token", SERVER_TOKEN),
                              announce=None, plex_token=None)
        local = surfaces(token_only, SERVER_TOKEN)
        check_plex_pass("token-gated without a plex.tv claim", local)
        check("advertising Plex Pass does not claim the token-gated server",
              not truthy(container(local["identity"][1]).get("claimed")), local["identity"])
        token_only.stop()
        # Watch state the cloud import is to clear: a watched, part-played, rated row the
        # cloud calls unplayed with no rating, and a rated row it sends the -1 clear for. An
        # unclaimed server serves no client (2026-10-19), so it is kept in a state file by a
        # start under --assert-claimed, as an install from before then kept its own.
        seed_state = os.path.join(directory, "seed.db")
        seed = Instance(directory, ports[0], ports[2], extra=("--assert-claimed", "--state", seed_state),
                        announce=None)
        library = "&identifier=com.plexapp.plugins.library"
        for path in ("/:/scrobble?key=%s" % UNPLAYED_KEY,
                     "/:/progress?key=%s&time=61000&state=stopped" % UNPLAYED_KEY,
                     "/:/rate?key=%s&rating=7" % UNPLAYED_KEY, "/:/rate?key=%s&rating=6" % CLEARED_KEY):
            seed.request("GET", path + library)
        local_state = {key: first_row(seed.request("GET", "/library/metadata/%s" % key))
                       for key in (UNPLAYED_KEY, CLEARED_KEY)}
        history_before = [row.get("ratingKey") for row in container(seed.request(
            "GET", "/status/sessions/history/all?type=0,1")[1]).get("Metadata") or []]
        check("before the claim the rows hold local view state and stars",
              all(local_state[UNPLAYED_KEY].get(k) for k in ("viewCount", "viewOffset", "lastViewedAt"))
              and local_state[UNPLAYED_KEY].get("userRating") == 7.0
              and local_state[CLEARED_KEY].get("userRating") == 6.0
              and local_state[CLEARED_KEY].get("lastRatedAt"),
              {key: {k: row.get(k) for k in ("viewCount", "viewOffset", "lastViewedAt", "userRating",
                                             "lastRatedAt")} for key, row in local_state.items()})
        seed.stop()

        # -- unclaimed, PLEX_TOKEN and --announce-url: nothing announced --------------
        # plex.tv applies a device PUT to the device that owns the token: the 2026-09-11
        # spike's unclaimed announce with zurg's PLEX_TOKEN rewrote the account's "zurg"
        # device row (findings, "Collateral change to the Plex account"; card #293).
        first = Instance(directory, ports[0], ports[2], extra=("--state", seed_state))
        time.sleep(5)  # two heartbeat intervals and more
        check("unclaimed with PLEX_TOKEN, nothing is announced before the claim",
              not stub.taken("servers.plex.tv", "/devices/.*", "PUT")
              and not stub.taken("plex.tv", "/api/v2/resources", "GET"),
              [(r["host"], r["path"]) for r in stub.records])
        check("unclaimed, a client is refused the rows",
              first.request("GET", "/library/metadata/%s" % UNPLAYED_KEY)[0] == 401)
        check("nothing reaches plex.tv's device or server records while unclaimed",
              not {(r["host"], r["path"]) for r in stub.records}
              & {("servers.plex.tv", "/devices/%s" % MACHINE), ("plex.tv", "/servers.xml")},
              {(r["host"], r["path"]) for r in stub.records})

        before = surfaces(first)
        check("unclaimed /identity reports claimed false",
              not truthy(container(before["identity"][1]).get("claimed")), before["identity"])
        check("unclaimed / and /myplex/account are refused",
              before["root"][0] == 401 and before["account"][0] == 401, (before["root"][0], before["account"][0]))
        check("no claim file before a claim", not os.path.exists(claim_file))

        status, body = first.request("POST", "/myplex/claim")
        check("a claim with no token is a 400 that reaches nothing", status == 400
              and not stub.taken("plex.tv", "/api/claim/exchange"), status)
        status, body = first.request("POST", "/myplex/claim?token=claim-WRONG")
        check("a refused exchange is a 500 and leaves the server unclaimed",
              status == 500 and not truthy(container(first.request("GET", "/identity")[1])
                                           .get("claimed")), (status, body))

        # -- the claim --------------------------------------------------------------
        claimed_at = time.time()
        stub.pubsub_gap = True
        # Two claims at once (a retried curl): only one may exchange the token, as the second
        # exchange is what reset the account's tokens on 2026-09-11.
        stub.exchange_delay = 1.5
        before = len(stub.taken("plex.tv", "/api/claim/exchange", "POST"))
        answers = []
        racers = [threading.Thread(target=lambda: answers.append(first.request("POST", "/myplex/claim?token=%s" % CLAIM_TOKEN)))
                  for _ in range(2)]
        for racer in racers:
            racer.start()
            time.sleep(0.2)
        for racer in racers:
            racer.join()
        stub.exchange_delay = 0
        check("two claims at once exchange the token once and the other is a 409",
              len(stub.taken("plex.tv", "/api/claim/exchange", "POST")) - before == 1
              and sorted(answer[0] for answer in answers) == [200, 409],
              ([answer[0] for answer in answers], len(stub.taken("plex.tv", "/api/claim/exchange", "POST")) - before))
        status, body = next((answer for answer in answers if answer[0] == 200), answers[0])
        myplex = (body or {}).get("MyPlex") if isinstance(body, dict) else None
        check("POST /myplex/claim answers the claimed /myplex/account",
              status == 200 and myplex and myplex.get("signInState") == "ok"
              and myplex.get("username") == EMAIL and myplex.get("subscriptionActive") in (True, 1)
              and myplex.get("subscriptionState") == "Active", (status, body))
        exchanges = stub.taken("plex.tv", "/api/claim/exchange", "POST")
        exchange = exchanges[-1] if exchanges else None
        releases = stub.taken("plex.tv", "/api/downloads/5.json", "GET")
        check("the claim reads plex.tv's release list first and names itself its newest PMS",
              releases and exchange and releases[0]["at"] < exchange["at"]
              and dict(sent(exchange))["x-plex-version"] == VERSION,
              (len(releases), exchange and sent(exchange)))
        check("the exchange POSTs the claim token with the server identity",
              exchange and exchange["query"] == [("token", CLAIM_TOKEN)]
              and exchange["body"] == b""
              and sent(exchange) == PMS_HEADERS
              and names(exchange["headers"])
              == names(recorded("claim", "POST", "/api/claim/exchange")["req_headers"]),
              exchange and (exchange["query"], sent(exchange)))
        # The registration a real PMS ran next: POST /servers.xml, the device PUT, the
        # pubsub stream, and -- once that is open -- a reachability check.
        connectivity = wait_for(lambda: stub.taken("plex.tv", "/api/servers/.*/connectivity", "PUT"), 10)
        publishes = stub.taken("plex.tv", "/servers.xml", "POST")
        publish = publishes[0] if publishes else None
        real = recorded("claim", "POST", "/servers.xml")
        body = publish and publish["body"].decode()
        shape = lambda text: re.sub(r'="[^"]*"', '=""', text)
        check("the claim POSTs /servers.xml with the server token, shaped as the recording",
              publish and publish["query"] == [("auth_token", SERVER_TOKEN)]
              and [k for k, _ in real["query"]] == ["auth_token"]
              and sent(publish) == PMS_HEADERS + [("content-type", "application/xml")]
              and names(publish["headers"], ("host", "content-length", "connection"))
              == names(real["req_headers"], ("host", "content-length", "connection"))
              and shape(re.sub(r'<Directory .*?</Directory>\n', "", body, flags=re.S))
              == shape(real["req_body"])
              and 'name="%s"' % FRIENDLY in body and 'machineIdentifier="%s"' % MACHINE in body
              and 'version="%s"' % VERSION in body
              and abs(int(re.search(r'date="(\d+)"', body).group(1)) / 1e6 - claimed_at) < 10,
              publish and (publish["query"], sent(publish), body))
        # ...and, as a PMS with libraries does, one <Directory> per library: without them plex.tv
        # stores no Sections and the server cannot be shared.
        libraries = container(first.request("GET", "/library/sections", token=ACCOUNT_TOKEN)[1]).get("Directory") or []
        directories = re.findall(r'<Directory .*?</Directory>\n', body or "", flags=re.S)
        real_directories = re.findall(r'<Directory .*?</Directory>\n', SECTIONS_PUBLISH["request"]["req_body"], flags=re.S)
        hashes = lambda rows: [hashlib.sha256(location["path"].encode()).hexdigest()
                               for row in rows for location in row.get("Location") or []]
        check("the claim publishes each library as a Directory, shaped as a real PMS's",
              libraries and len(directories) == len(libraries)
              and ('<MediaContainer size="%d">' % (1 + len(libraries))) in body
              and all(re.sub(r'<Location [^\n]*\n', "", shape(mine))
                      == re.sub(r'<Location [^\n]*\n', "", shape(real_directories[0]))
                      for mine in directories)
              and re.findall(r'pathHash="([0-9a-f]+)"', body) == hashes(libraries)
              and re.findall(r'pathHash="([0-9a-f]+)"', SECTIONS_PUBLISH["request"]["req_body"])
              == hashes([{"Location": SECTIONS_PUBLISH["section_locations"]}])
              and all('key="%s"' % row["key"] in mine and 'uuid="%s"' % row["uuid"] in mine
                      for row, mine in zip(libraries, directories)),
              (len(libraries), directories))
        puts = [r for r in stub.taken("servers.plex.tv", "/devices/.*", "PUT")
                if publish and 0 <= r["at"] - publish["at"] < 1.0
                and dict(r["query"])["X-Plex-Token"] == SERVER_TOKEN]
        check("the claim announces at once after it, with the server's own token", puts,
              [(r["at"] - claimed_at, dict(r["query"])["X-Plex-Token"])
               for r in stub.taken("servers.plex.tv", "/devices/.*", "PUT")])
        # -- claimed: the announce, shaped as a real PMS's ------------------------------
        announces = wait_for(lambda: len([r for r in stub.taken("servers.plex.tv", "/devices/.*", "PUT")
                                          if r["at"] > publish["at"] + 1.0]) >= 2
                             and [r for r in stub.taken("servers.plex.tv", "/devices/.*", "PUT")
                                  if r["at"] > publish["at"] + 1.0], 12) or [] if publish else []
        check("the announce is renewed on --heartbeat-interval", len(announces) >= 2,
              [r["path"] for r in stub.records])
        if announces:
            put = announces[0]
            check("announce is PUT servers.plex.tv/devices/{machineIdentifier}",
                  put["path"] == "/devices/%s" % MACHINE and put["body"] == b"", put["path"])
            check("announce query is the recorded five, in order, with the server token, and the LAN connection",
                  put["query"] == connections(ANNOUNCE_URL, ports[0]) + [("httpsEnabled", "1"),
                                   ("httpsRequired", "0"), ("dnsRebindingProtection", "0"),
                                   ("X-Plex-Token", SERVER_TOKEN)], put["query"])
            check("announce carries the recorded thirteen headers, in order",
                  sent(put) == [
                      ("user-agent", "PlexMediaServer/%s" % VERSION), ("accept", "*/*"),
                      ("accept-encoding", "gzip"),
                      ("x-plex-client-identifier", MACHINE), ("x-plex-version", VERSION),
                      ("x-plex-provides", "server"), ("x-plex-platform", "Linux"),
                      ("x-plex-product", "Plex Media Server"),
                      ("x-plex-platform-version", "6.1"), ("x-plex-device-name", FRIENDLY),
                      ("x-plex-device", "PC"), ("x-plex-model", "x86_64"),
                      ("x-plex-device-vendor", "Docker")], sent(put))
            # The three PUTs a real 1.43.4 PMS made (plexlab's capture/outbound.jsonl).
            real = ANNOUNCES[0]
            check("the recorded announces agree with each other",
                  all(a["url"] == real["url"] and a["query"] == real["query"]
                      and a["headers"] == real["headers"] for a in ANNOUNCES), len(ANNOUNCES))
            check("announce goes to the recorded origin with the recorded query keys and headers",
                  "https://%s" % put["host"] == real["origin"]
                  and [k for k, _ in put["query"]][len(lan(ports[0])):] == [k for k, _ in real["query"]]
                  and [k for k, _ in sent(put)] == names(real["headers"])
                  and dict(sent(put))["accept"] == dict(real["headers"])["accept"]
                  and "natLoopbackSupported" not in dict(put["query"]),
                  (put["host"], put["query"], sent(put)))
            gap = announces[1]["at"] - announces[0]["at"]
            check("renewal follows the interval, not a busy loop", 1.0 <= gap <= 6.0, gap)
        visible = stub.taken("plex.tv", "/api/v2/resources", "GET")
        check("each announce is verified against /api/v2/resources",
              visible and visible[0]["query"] == [("includeHttps", "1"), ("includeRelay", "1"),
                                                 ("includeIPv6", "1")]
              and sent(visible[0]) == [("x-plex-token", SERVER_TOKEN),
                                       ("x-plex-client-identifier", MACHINE),
                                       ("accept", "application/json")],
              visible and (visible[0]["query"], sent(visible[0])))
        subscriptions = stub.taken("pubsub.plex.tv", "/sub/eventsource/.*", "GET")
        real = RECORDED["pubsub"]["request"]
        check("then subscribes to pubsub as the recording did",
              subscriptions and publish and subscriptions[0]["at"] > publish["at"]
              and subscriptions[0]["path"] == "/sub/eventsource/%d/%s" % (ACCOUNT_ID, MACHINE)
              and re.fullmatch(r"/sub/eventsource/\d+/[0-9a-f]{40}", real["path"])
              and subscriptions[0]["query"] == [("X-Plex-Token", SERVER_TOKEN)]
              and [k for k, _ in real["query"]] == ["X-Plex-Token"]
              and names(subscriptions[0]["headers"]) == names(real["headers"])
              and sent(subscriptions[0])[0] == ("user-agent",
                                                "PlexMediaServer-EventSourceClient/%s" % VERSION),
              subscriptions and (subscriptions[0]["path"], subscriptions[0]["query"],
                                 sent(subscriptions[0])))
        real = recorded("claimed_start", "PUT", r"/api/servers/[0-9a-f]+/connectivity")
        check("once subscribed it asks plex.tv for a reachability check, as the recording did",
              connectivity and subscriptions and connectivity[0]["at"] > subscriptions[0]["at"]
              and connectivity[0]["at"] - subscriptions[0]["at"] < 2
              and connectivity[0]["path"] == "/api/servers/%s/connectivity" % MACHINE
              and [k for k, _ in connectivity[0]["query"]] == ["X-Plex-Token", "asyncIdentifier"]
              and dict(connectivity[0]["query"])["X-Plex-Token"] == SERVER_TOKEN
              and re.fullmatch(UUID4, dict(connectivity[0]["query"])["asyncIdentifier"])
              and [k for k, _ in real["query"]] == ["X-Plex-Token", "asyncIdentifier"]
              # the recorded PUT went out before plex.tv's verdict named its id
              and RECORDED["pubsub"]["connectivity_put_after_s"]
              < next(e["after_s"] for e in RECORDED["pubsub"]["events"] if e["data"].startswith("data:"))
              and sent(connectivity[0]) == PMS_HEADERS
              and names(connectivity[0]["headers"]) == names(real["req_headers"]),
              connectivity and (connectivity[0]["query"], sent(connectivity[0])))

        # -- a library added, renamed or removed is published again ---------------------
        # A real PMS republishes on every change; plex.tv shares only the libraries it was
        # last sent, so one added after the claim could not be shared until a restart.
        def published_titles(after):
            def latest():
                posts = [r for r in stub.taken("plex.tv", "/servers.xml", "POST") if r["at"] > after]
                return posts and re.findall(r'<Directory [^>]*title="([^"]*)"', posts[-1]["body"].decode())
            return latest
        titles = [row["title"] for row in libraries]
        mark = precise_time()
        status, created = first.request(
            "POST", "/library/sections?name=Republish+Probe&type=movie&agent=tv.plex.agents.movie"
            "&scanner=Plex+Movie&language=en-US&location=%2Fdata%2Fprobe", token=ACCOUNT_TOKEN)
        added = (container(created) or {}).get("Directory", [{}])[0].get("key") if isinstance(created, dict) else None
        seen = wait_for(lambda: (t := published_titles(mark)()) and "Republish Probe" in t and t, 10)
        check("a library added after the claim is published to plex.tv at once",
              status == 201 and added and seen == titles + ["Republish Probe"], (status, seen))
        mark = precise_time()
        status, _ = first.request(
            "PUT", "/library/sections/%s?agent=tv.plex.agents.movie&name=Republish+Renamed" % added,
            token=ACCOUNT_TOKEN)
        seen = wait_for(lambda: (t := published_titles(mark)()) and "Republish Renamed" in t and t, 10)
        check("a renamed library is published again under its new name",
              status == 200 and seen == titles + ["Republish Renamed"], (status, seen))
        mark = precise_time()
        status, _ = first.request("DELETE", "/library/sections/%s" % added, token=ACCOUNT_TOKEN)
        seen = wait_for(published_titles(mark), 10)
        check("a removed library is dropped from what plex.tv holds",
              status == 200 and seen == titles, (status, seen))
        # A library a source's `directories` makes is published as Add Library's is, so it can
        # be shared: the source API is no client request and passes no republish of its own.
        mark = precise_time()
        conn = http.client.HTTPConnection("127.0.0.1", first.port, timeout=15)
        conn.request("PUT", "/rex/sources/republish", json.dumps(
            {"url": "http://127.0.0.1:9/dav", "directories": [{"name": "anime", "shows": "Republish Anime"}]}),
            {"Content-Type": "application/json"})
        status = conn.getresponse().status
        conn.close()
        seen = wait_for(lambda: (t := published_titles(mark)()) and "Republish Anime" in t and t, 10)
        check("a library a source's directories makes is published to plex.tv at once",
              status == 200 and seen == titles + ["Republish Anime"], (status, seen))
        declared = [row["key"] for row in container(first.request("GET", "/library/sections", token=ACCOUNT_TOKEN)[1])
                    .get("Directory") or [] if row["title"] == "Republish Anime"]
        mark = precise_time()
        for key in declared:
            first.request("DELETE", "/library/sections/%s" % key, token=ACCOUNT_TOKEN)
        wait_for(published_titles(mark), 10)
        asked = connectivity and dict(connectivity[0]["query"])["asyncIdentifier"]

        claim_now = surfaces(first, ACCOUNT_TOKEN)
        exchanged = len(stub.taken("plex.tv", "/api/claim/exchange", "POST"))
        status, body = first.request("POST", "/myplex/claim?token=%s" % CLAIM_TOKEN, token=ACCOUNT_TOKEN)
        check("a claimed server refuses another claim without asking plex.tv",
              status == 409 and len(stub.taken("plex.tv", "/api/claim/exchange", "POST")) == exchanged,
              (status, body))
        check("claimed /identity reports claimed true at once",
              truthy(container(claim_now["identity"][1]).get("claimed")), claim_now["identity"])
        check_plex_pass("claimed before the owner refresh", claim_now)
        root = container(claim_now["root"][1])
        check("claimed / names the owner's email and signs in",
              root.get("myPlexUsername") == EMAIL and root.get("myPlexSigninState") == "ok"
              and truthy(root.get("myPlexSubscription")),
              {k: root.get(k) for k in ("myPlexUsername", "myPlexSigninState", "myPlexSubscription")})
        providers = container(claim_now["providers"][1])
        check("claimed /media/providers names the owner's email and signs in",
              providers.get("myPlexUsername") == EMAIL and providers.get("myPlexSigninState") == "ok",
              {k: providers.get(k) for k in ("myPlexUsername", "myPlexSigninState")})
        status, accounts = first.request("GET", "/accounts", token=ACCOUNT_TOKEN)
        check("with no --owner-username the claimed account's username names the owner",
              status == 200 and [row.get("name") for row in container(accounts).get("Account", [])][:1] == [OWNER],
              (status, accounts))
        check("claimed PlexOnlineMail is the owner's email",
              pref(claim_now["prefs"][1], "PlexOnlineMail") == EMAIL,
              pref(claim_now["prefs"][1], "PlexOnlineMail"))
        check("the owner's feature UUIDs are absent before its refresh",
              not stub.taken("servers.plex.tv", "/api/v2/features")
              and not set(FEATURE_UUIDS).intersection(root.get("ownerFeatures", "").split(",")),
              root.get("ownerFeatures"))

        # The owner read, then the feature table eleven seconds later (cycle 47).
        refreshed = wait_for(lambda: stub.taken("servers.plex.tv", "/api/v2/features"), 20)
        users = stub.taken("servers.plex.tv", "/api/v2/user", "GET")
        check("the claim starts the owner refresh: /api/v2/user with the server token",
              users and users[0]["query"] == [("includeSubscriptions", "1"), ("includeProviders", "1")]
              and sent(users[0]) == IDENTITY + [("accept", "application/xml"),
                                                ("x-plex-token", SERVER_TOKEN)],
              users and (users[0]["query"], sent(users[0])))
        check("the feature table follows the owner read by the measured eleven seconds",
              refreshed and users and 10.0 <= refreshed[0]["at"] - users[0]["at"] <= 14.0
              and refreshed[0]["query"] == [("X-Plex-Token", SERVER_TOKEN)]
              and sent(refreshed[0]) == IDENTITY + [("accept", "application/xml")],
              refreshed and users and (refreshed[0]["at"] - users[0]["at"], sent(refreshed[0])))
        time.sleep(0.5)
        after = surfaces(first, ACCOUNT_TOKEN)
        check_plex_pass("after an upstream feature list with no pass", after)
        features = container(after["root"][1]).get("ownerFeatures", "")
        check("ownerFeatures gain the account's feature UUIDs",
              set(FEATURE_UUIDS).issubset(features.split(",")), features)

        consent = stub.taken("servers.plex.tv", "/api/v2/server/users/.*/view_state_sync")
        services = stub.taken("servers.plex.tv", "/api/v2/server/users/services")
        pages = stub.taken("scrobbles.plex.tv", "/state/.*")
        check("the claim starts the cloud import: consent with the server token",
              consent and consent[0]["path"] == "/api/v2/server/users/%d/view_state_sync" % ACCOUNT_ID
              and consent[0]["query"] == []
              and sent(consent[0]) == IDENTITY[:1] + [
                  ("x-plex-product", "Plex Media Server"), ("x-plex-version", VERSION),
                  ("x-plex-platform", "Linux"), ("x-plex-platform-version", "6.1"),
                  ("x-plex-device", "PC"), ("x-plex-device-name", FRIENDLY),
                  ("x-plex-provides", "server"), ("accept", "*/*"),
                  ("user-agent", "PlexMediaServer/%s" % VERSION),
                  ("content-type", "application/json"), ("x-plex-token", SERVER_TOKEN)],
              consent and sent(consent[0]))
        check("the scrobbling credential is read with auth_token and the server token",
              services and services[0]["query"] == [("auth_token", SERVER_TOKEN)]
              and sent(services[0]) == [
                  ("user-agent", "PlexMediaServer/%s" % VERSION), ("accept", "application/xml"),
                  ("x-plex-client-identifier", MACHINE), ("x-plex-version", VERSION),
                  ("x-plex-provides", "server"), ("x-plex-platform", "Linux"),
                  ("x-plex-product", "Plex Media Server"), ("x-plex-platform-version", "6.1"),
                  ("x-plex-device-name", FRIENDLY), ("x-plex-device", "PC"),
                  ("x-plex-token", SERVER_TOKEN)],
              services and (services[0]["query"], sent(services[0])))
        check("the state page is read with the decrypted bearer and an empty cursor",
              pages and pages[0]["path"] == "/state/%d" % ACCOUNT_ID
              and pages[0]["query"] == [("after", ""), ("count", "100")]
              and sent(pages[0]) == [
                  ("user-agent", "PlexMediaServer/%s" % VERSION), ("accept", "*/*"),
                  ("authorization", "Bearer " + BEARER), ("content-type", "application/json"),
                  ("x-plex-version", VERSION), ("x-plex-product", "Plex Media Server")],
              pages and (pages[0]["query"], sent(pages[0])))
        watched = (container(after["watched"][1]).get("Metadata") or [{}])[0]
        check("a complete cloud row is watched and rated here, at the cloud's times",
              watched.get("viewCount") == 1 and watched.get("lastViewedAt") == 1789591000
              and watched.get("userRating") == 8.0 and watched.get("lastRatedAt") == 1789591000,
              {k: watched.get(k) for k in ("viewCount", "lastViewedAt", "userRating", "lastRatedAt")})
        unplayed = first_row(first.request("GET", "/library/metadata/%s" % UNPLAYED_KEY, token=ACCOUNT_TOKEN))
        check("an unplayed cloud row clears view state, and no rating leaves the stars alone",
              not any(key in unplayed for key in ("viewCount", "viewOffset", "lastViewedAt"))
              and unplayed.get("userRating") == 7.0
              and unplayed.get("lastRatedAt") == local_state[UNPLAYED_KEY].get("lastRatedAt"),
              {k: unplayed.get(k) for k in ("viewCount", "viewOffset", "lastViewedAt", "userRating",
                                            "lastRatedAt")})
        cleared = first_row(first.request("GET", "/library/metadata/%s" % CLEARED_KEY, token=ACCOUNT_TOKEN))
        check("an explicit cloud rating of -1 clears the stars",
              "userRating" not in cleared and "lastRatedAt" not in cleared,
              {k: cleared.get(k) for k in ("userRating", "lastRatedAt")})
        history = container(first.request("GET", "/status/sessions/history/all?type=0,1",
                                          token=ACCOUNT_TOKEN)[1]).get("Metadata") or []
        check("an import is not a play: no history row beyond the local scrobble",
              [row.get("ratingKey") for row in history] == history_before,
              [row.get("ratingKey") for row in history])

        # #515: a scrobble by the owner pushes the row's state up to plex.tv, the symmetric
        # POST of the import read (measured 201). Owner only, and only with the secret set.
        first.request("GET", "/:/scrobble?key=%s&identifier=com.plexapp.plugins.library" % WATCHED_KEY,
                      token=ACCOUNT_TOKEN)
        pushes = wait_for(lambda: stub.taken("scrobbles.plex.tv", "/state", "POST"), 10)
        push = pushes[-1] if pushes else None
        body = json.loads(push["body"]) if push else {}
        item = (body.get("items") or [{}])[0]
        check("a scrobble pushes the row's watched state to plex.tv, owner in the body",
              push is not None and body.get("user") == ACCOUNT_ID
              and item.get("guid") == WATCHED_GUID and item.get("viewState") == "complete",
              (body.get("user"), item))
        check("the push carries the same Bearer the read half uses",
              push is not None and ("authorization", "Bearer " + BEARER) in sent(push)
              and ("x-plex-product", "Plex Media Server") in sent(push),
              push and sent(push))
        before_unplayed = len(stub.taken("scrobbles.plex.tv", "/state", "POST"))
        first.request("GET", "/:/unscrobble?key=%s&identifier=com.plexapp.plugins.library" % WATCHED_KEY,
                      token=ACCOUNT_TOKEN)
        unplayed = wait_for(
            lambda: len(stub.taken("scrobbles.plex.tv", "/state", "POST")) > before_unplayed, 10)
        last = stub.taken("scrobbles.plex.tv", "/state", "POST")[-1] if unplayed else None
        unplayed_item = (json.loads(last["body"]).get("items") or [{}])[0] if last else {}
        check("an unscrobble pushes the cleared (unplayed) state",
              last is not None and unplayed_item.get("guid") == WATCHED_GUID
              and unplayed_item.get("viewState") == "unplayed",
              unplayed_item)

        saved = read_json(claim_file)
        saved.pop("access_tokens", None)
        check("the claim file keeps identity version, credentials, owner, features, id and cursor",
              saved == {"machine": MACHINE, "version": VERSION,
                        "token": SERVER_TOKEN, "owner": OWNER, "email": EMAIL,
                        "feature_uuids": FEATURE_UUIDS, "account_id": ACCOUNT_ID,
                        "view_state_cursor": "opaque-cursor-1"}, saved)
        # Windows has no mode bits: a profile's folders are private to their user instead.
        check("the claim file is private (0600)",
              os.path.exists(claim_file) and (os.name == "nt" or stat.S_IMODE(os.stat(claim_file).st_mode) == 0o600),
              os.path.exists(claim_file) and oct(os.stat(claim_file).st_mode))
        claim_lines = [("INFO", r"CLAIMED by %s; server token stored" % OWNER),
                       ("INFO", r"servers\.xml POST -> 422"),
                       ("INFO", r"pubsub subscribed for %s" % MACHINE),
                       ("INFO", r"connectivity PUT -> 200 b''"),
                       ("INFO", r"pubsub: reachability 0 for asyncIdentifier %s" % re.escape(str(asked))),
                       ("ERROR", r"claim exchange failed: .*")]
        # plex.tv's verdict comes down the pubsub stream whenever it is sent, so a slow runner
        # stopped rex before logging it: wait for the lines, then stop.
        deadline = time.time() + 30
        while time.time() < deadline and not all(logged(first.output(), *line) for line in claim_lines):
            time.sleep(0.2)
        stub.clear()
        first.stop()
        first_log = first.output()
        check("startup says the claim state, the token gate and where it listens",
              logged(first_log, "INFO", r"claim state: unclaimed")
              and logged(first_log, "INFO", r"token gate: OFF -- unclaimed: no client is served until the "
                                            r"claim, taken only from this machine and its private networks "
                                            r"\(allowedNetworks\)")
              and logged(first_log, "INFO", r"rex on http://\S+:%d  machine=%s  items=\d+  "
                                            r"parts=proxy" % (ports[0], MACHINE)),
              first_log[-3000:])
        check("the heartbeat and the proxy-behind-a-public-URL warning are logged",
              logged(first_log, "INFO", r"heartbeat every 2s for machine %s -> %s"
                     % (MACHINE, re.escape(",".join(uri for _, uri in connections(ANNOUNCE_URL, ports[0])))))
              and logged(first_log, "WARNING", r"part-mode=proxy behind a public URL: .*"),
              first_log[-3000:])
        missing = [message for level, message in claim_lines if not logged(first_log, level, message)]
        check("the claim is logged, and its connectivity PUT", not missing,
              "missing %s in %s" % (missing, first_log[-2000:]))
        stub.pubsub_gap = False

        # -- restart: the claim survives -------------------------------------------
        second = Instance(directory, ports[1], ports[2], extra=("--verbose",), announce=ANNOUNCE_URLS)
        restarted = surfaces(second, ACCOUNT_TOKEN)
        check_plex_pass("after a claimed restart", restarted)
        check("after a restart /identity is still claimed",
              truthy(container(restarted["identity"][1]).get("claimed")), restarted["identity"])
        check("after a restart / still names the owner and the account's features",
              container(restarted["root"][1]).get("myPlexUsername") == EMAIL
              and container(restarted["root"][1]).get("ownerFeatures") == features,
              {k: container(restarted["root"][1]).get(k) for k in ("myPlexUsername", "ownerFeatures")})
        check("after a restart /myplex/account still signs in as the owner",
              restarted["account"][1]["MyPlex"].get("signInState") == "ok"
              and restarted["account"][1]["MyPlex"].get("username") == EMAIL, restarted["account"])
        check("no second exchange: the stored server token is reused",
              not stub.taken("plex.tv", "/api/claim/exchange"), [r["path"] for r in stub.records])
        answered = wait_for(lambda: stub.taken("plex.tv", "/api/servers/.*/connectivity", "PUT"), 10)
        check("a claimed startup publishes, resubscribes and asks for a reachability check again",
              stub.taken("plex.tv", "/servers.xml", "POST")
              and stub.taken("pubsub.plex.tv", "/sub/eventsource/%d/%s" % (ACCOUNT_ID, MACHINE))
              and answered and re.fullmatch(UUID4, dict(answered[0]["query"])["asyncIdentifier"]),
              [(r["host"], r["path"]) for r in stub.records])
        republished = [r["body"].decode() for r in stub.taken("plex.tv", "/servers.xml", "POST")]
        check("a claimed startup publishes its libraries again, so plex.tv keeps them shareable",
              republished and len(re.findall(r"<Directory ", republished[-1])) == len(libraries) > 0,
              republished[-1:])
        beats = stub.taken("servers.plex.tv", "/devices/.*", "PUT")
        check("a claimed startup announces with the server's own token",
              beats and dict(beats[0]["query"])["X-Plex-Token"] == SERVER_TOKEN,
              beats and beats[0]["query"])
        real = [k for k, _ in CONNECTIONS["query"]]
        check("two --announce-url connections are two Connection[][uri] pairs, as a real PMS sends",
              beats and beats[0]["query"] == connections(ANNOUNCE_URLS, ports[1])
              + [("httpsEnabled", "1"), ("httpsRequired", "0"), ("dnsRebindingProtection", "0"),
                 ("X-Plex-Token", SERVER_TOKEN)]
              and real[:17] == ["Connection[][uri]"] * 17 and real[17] == "httpsEnabled",
              beats and beats[0]["query"])

        # -- claimed: the token gate is up, as on a real PMS -------------------------
        access_path = "/api/v2/server/access_tokens"
        reads = lambda: stub.taken("plex.tv", access_path, "GET")
        startup = [r for r in reads() if r["query"] == [("auth_token", SERVER_TOKEN)]]
        publishes = stub.taken("plex.tv", "/servers.xml", "POST")
        real = recorded("claimed_start", "GET", access_path)
        check("a claimed startup reads plex.tv's access-token list first, as the recording did",
              startup and publishes and startup[0]["at"] < publishes[0]["at"]
              and [k for k, _ in real["query"]] == ["auth_token"]
              and sent(startup[0]) == PMS_HEADERS + [("x-plex-token", SERVER_TOKEN)]
              and names(startup[0]["headers"]) == names(real["req_headers"]),
              [(r["query"], sent(r)) for r in reads()])
        check("claimed: /identity still answers without a token",
              second.request("GET", "/identity")[0] == 200)
        for label, path in (("the library", "/library/sections"),
                            ("an item", "/library/metadata/%s" % WATCHED_KEY),
                            ("the account", "/myplex/account")):
            status, body = second.request("GET", path, raw=True)
            check("claimed: no token is the measured 401 on %s" % label,
                  status == 401 and b"401 Unauthorized" in body, (status, body[:120]))
        check("claimed: the server's own token opens it",
              second.request("GET", "/library/sections", token=SERVER_TOKEN)[0] == 200)
        check("claimed: a token plex.tv lists opens it, as a header or in the query",
              second.request("GET", "/library/sections", token=ACCOUNT_TOKEN)[0] == 200
              and second.request("GET", "/library/sections?X-Plex-Token=%s" % DEVICE_TOKEN)[0] == 200)
        time.sleep(ACCESS_WINDOW + 0.5)
        before = len(reads())
        status = second.request("GET", "/library/sections", token=UNLISTED_TOKEN)[0]
        asked = reads()[before:]
        check("claimed: a token plex.tv does not list is a 401, after one re-read naming it",
              status == 401 and len(asked) == 1
              and asked[0]["query"] == [("auth_token", SERVER_TOKEN), ("unknownToken", UNLISTED_TOKEN)]
              and [k for k, _ in ACCESS["request"]["query_on_unknown_token"]]
              == ["auth_token", "unknownToken"]
              and sent(asked[0]) == PMS_HEADERS + [("x-plex-token", SERVER_TOKEN)],
              (status, [(r["query"], sent(r)) for r in asked]))
        with stub.lock:
            stub.late_tokens.append(LATE_TOKEN)
        before = len(reads())
        status = second.request("GET", "/library/sections", token=LATE_TOKEN)[0]
        check("claimed: within the measured window an unknown token is refused without asking again",
              status == 401 and len(reads()) == before, (status, len(reads()) - before))
        time.sleep(ACCESS_WINDOW + 0.5)
        status = second.request("GET", "/library/sections", token=LATE_TOKEN)[0]
        check("claimed: a token plex.tv starts listing opens it at the next re-read",
              status == 200 and len(reads()) == before + 1
              and dict(reads()[-1]["query"]).get("unknownToken") == LATE_TOKEN,
              (status, [r["query"] for r in reads()[before:]]))
        check("claimed: a listed row with tokenDisabled=1 is refused",
              second.request("GET", "/library/sections", token=DISABLED_TOKEN)[0] == 401)
        delegation = "/security/token?type=delegation&scope=all"
        check("claimed: /security/token is 403 to an unlisted token and answers a listed one",
              second.request("GET", delegation, token=UNLISTED_TOKEN)[0] == 403
              and second.request("GET", delegation, token=ACCOUNT_TOKEN)[0] == 200)
        # The token is read as the gate reads it: an empty header gives way to the query's. Read
        # its own way here, an empty header was the token and the delegation a 403.
        def empty_header(path):
            conn = http.client.HTTPConnection("127.0.0.1", second.port, timeout=15)
            try:
                conn.request("GET", path + "&X-Plex-Token=" + ACCOUNT_TOKEN,
                             headers={"Accept": "application/json", "X-Plex-Token": ""})
                response = conn.getresponse()
                response.read()
                return response.status
            finally:
                conn.close()
        check("claimed: /security/token reads its token as the gate does",
              empty_header("/library/sections?type=1") == 200 and empty_header(delegation) == 200,
              (empty_header("/library/sections?type=1"), empty_header(delegation)))
        # Measured on a claimed 1.42.2 PMS (2026-10-13): the minted token opens the library as
        # a header or in the query, and is refused only a token of its own.
        status, body = second.request("GET", delegation, token=ACCOUNT_TOKEN)
        transient = (container(body) or {}).get("token") if status == 200 else None
        check("claimed: a /security/token token opens the server, but mints no other",
              transient and transient.startswith("transient-")
              and second.request("GET", "/library/sections", token=transient)[0] == 200
              and second.request("GET", "/library/sections?X-Plex-Token=%s" % transient)[0] == 200
              and second.request("GET", delegation, token=transient)[0] == 403,
              (status, transient))

        refreshed = wait_for(lambda: stub.taken("servers.plex.tv", "/api/v2/features"), 20)
        users = stub.taken("servers.plex.tv", "/api/v2/user")
        check("a claimed startup refreshes the owner, then the features",
              len(users) == 1 and refreshed and users[0]["at"] < refreshed[0]["at"],
              [(r["host"], r["path"]) for r in stub.records])
        pages = wait_for(lambda: stub.taken("scrobbles.plex.tv", "/state/.*"), 10)
        check("a claimed startup resumes the cloud import from the stored cursor",
              pages and pages[0]["query"] == [("after", "opaque-cursor-1"), ("count", "100")],
              pages and pages[0]["query"])
        time.sleep(0.5)
        status, files = log_archive(second, ACCOUNT_TOKEN)
        rex_log = files.get("Plex Media Server.log", "")
        check("Download Logs hands back the startup lines, claimed",
              status == 200 and logged(rex_log, "INFO", r"claim state: CLAIMED by %s" % OWNER,
                                       ARCHIVE_LINE)
              and logged(rex_log, "INFO", r"token gate: ENFORCED -- claimed: the server's own "
                                              r"token and the ones plex\.tv lists for it", ARCHIVE_LINE),
              (status, sorted(files), rex_log[-1500:]))
        check("Download Logs' request log masks a query-string token",
              DEVICE_TOKEN not in files.get("requests.log", "")
              and "X-Plex-Token=xxxxxxxxxxxxxxxxxxxx" in files.get("requests.log", ""),
              [line for line in files.get("requests.log", "").splitlines() if "oken" in line][:5])
        check("Download Logs carries the request log",
              re.search(r"^GET /identity$", files.get("requests.log", ""), re.M) is not None,
              files.get("requests.log", "")[-500:])
        check("the owner refresh and the cursor persist across the restart",
              read_json(claim_file).get("view_state_cursor") == "opaque-cursor-2", "cursor")
        second.stop()

        # -- the server record is sent again every day ---------------------------------
        # plexlab's PMS POSTs /servers.xml every 24.0 h (capture/outbound.jsonl). A rex that
        # sent it only at its start was listed with `accessToken: null` eleven days in, and
        # Plex for iOS 2026.22.0 then sent `X-Plex-Token: null` (rex-fun, 2026-11-22).
        # Keep the old heartbeat on its receiver through the restart. A PUT from
        # this instance can reach its handler even after the child has exited.
        stub.clear()
        mark = precise_time()
        daily = Instance(directory, ports[1], ports[2], announce=ANNOUNCE_URLS,
                         env_extra={"REX_SERVERS_REPUBLISH_S": "2"})
        again = wait_for(lambda: len([r for r in stub.taken("plex.tv", "/servers.xml", "POST")
                                      if r["at"] > mark]) >= 3 or None, 12)
        posts = [r for r in stub.taken("plex.tv", "/servers.xml", "POST") if r["at"] > mark]
        check("a claimed server POSTs /servers.xml again on its daily timer, libraries included",
              again and all(r["query"] == [("auth_token", SERVER_TOKEN)] for r in posts)
              and all(re.findall(r'<Directory [^>]*title="[^"]*"', r["body"].decode())
                      == re.findall(r'<Directory [^>]*title="[^"]*"', posts[0]["body"].decode())
                      for r in posts) and "<Directory " in posts[0]["body"].decode(),
              [(r["at"] - mark, len(r["body"])) for r in posts])
        daily.stop()

        second_log = second.output()
        check("a claimed startup logs the loaded claim",
              logged(second_log, "INFO", r"loaded claim for %s \(owner %s\)" % (MACHINE, OWNER))
              and logged(second_log, "INFO", r"claim state: CLAIMED by %s" % OWNER),
              second_log[-3000:])
        # Then the app that asked, from its X-Plex-Product header (a native app's only one).
        check("--verbose logs each request line at DEBUG, with its X-Plex-Product",
              logged(second_log, "DEBUG", r'"GET /identity HTTP/1\.1" 200 - "Plex Web"'),
              second_log[-3000:])
        check("--verbose request lines mask a query-string token",
              DEVICE_TOKEN not in second_log
              and logged(second_log, "DEBUG", r'"GET /library/sections\?X-Plex-Token=x{20} HTTP/1\.1" 200 - "Plex Web"'),
              [line for line in second_log.splitlines() if "oken=" in line][:5])
        check("without --verbose there are no request lines",
              not logged(first_log, "DEBUG", r'".*'), "first run had DEBUG lines")

        # -- restart while plex.tv refuses the list: the last one read still holds -----
        kept = read_json(claim_file).get("access_tokens") or []
        check("the claim file keeps the enabled access tokens plex.tv listed",
              ACCOUNT_TOKEN in kept and DEVICE_TOKEN in kept and DISABLED_TOKEN not in kept, kept)
        before_refresh = read_json(claim_file)
        # Clearing the list raced the previous server's last heartbeat. Keep
        # the same claim on disk, but listen for the new server separately.
        stub.shutdown()
        stub.server_close()
        stub = Stub(free_port())
        stub.refuse_access = True
        stub.user_id = ACCOUNT_ID + 1
        stub.broken_features = True
        threading.Thread(target=stub.serve_forever, daemon=True).start()
        # A plain-http connection URI: the reference announced httpsEnabled=1 beside one.
        third = Instance(directory, ports[0], stub.server_address[1], announce="http://10.0.0.1:32400")
        check("a restart whose list read fails still lets listed tokens in",
              wait_for(lambda: stub.taken("plex.tv", access_path, "GET"), 10)
              and third.request("GET", "/library/sections", token=ACCOUNT_TOKEN)[0] == 200
              and third.request("GET", "/library/sections?X-Plex-Token=%s" % DEVICE_TOKEN)[0] == 200
              and third.request("GET", "/library/sections", token=DISABLED_TOKEN)[0] == 401,
              third.output()[-1500:])
        beats = wait_for(lambda: stub.taken("servers.plex.tv", "/devices/.*", "PUT"), 10)
        check("a restart announces only its new URL and current LAN connection",
              beats and all([pair for pair in beat["query"] if pair[0] == "Connection[][uri]"]
                            == connections("http://10.0.0.1:32400", ports[0]) for beat in beats),
              [pair for beat in beats for pair in beat["query"] if pair[0] == "Connection[][uri]"])
        check("httpsEnabled does not follow the connection URI's scheme",
              beats and [pair for pair in beats[0]["query"] if pair[0] != "Connection[][uri]"][:1] == [("httpsEnabled", "1")]
              and beats[0]["query"][0] == ("Connection[][uri]", "http://10.0.0.1:32400"),
              beats and beats[0]["query"])
        broken = wait_for(lambda: stub.taken("servers.plex.tv", "/api/v2/features"), 20)
        time.sleep(0.5)
        after_refresh = read_json(claim_file)
        check("an owner read and a broken feature table change nothing: one last-good update",
              broken and stub.taken("servers.plex.tv", "/api/v2/user")
              and after_refresh.get("account_id") == before_refresh.get("account_id") == ACCOUNT_ID
              and after_refresh.get("feature_uuids") == before_refresh.get("feature_uuids") == FEATURE_UUIDS,
              {k: (before_refresh.get(k), after_refresh.get(k)) for k in ("account_id", "feature_uuids")})
        third.stop()
    finally:
        for instance in LIVE:
            if instance.proc.poll() is None:
                instance.proc.kill()
                instance.proc.wait()
        stub.shutdown()
        stub.server_close()
        shutil.rmtree(directory, ignore_errors=True)

    placeholder_identity()
    refused_claim()
    signed_out()
    server_token_setup()
    version_identity()
    catalog_metadata_identity()
    passed = sum(results)
    print("%d/%d checks passed" % (passed, len(results)))
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
