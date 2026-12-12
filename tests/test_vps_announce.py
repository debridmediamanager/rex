"""Run in an isolated Linux network namespace with a public IPv4 and no outside link.

    sudo unshare -n sh -ec '
      ip link set lo up
      ip link add eth0 type dummy
      ip addr add 45.92.22.1/32 dev eth0
      ip link set eth0 up
      ip route add default dev eth0
      exec runuser -u "$SUDO_USER" -- python3 tests/test_vps_announce.py'

Both the provider and plex.tv are the loopback stubs from test_rex_direct.
"""
import json
import os
import tempfile
import threading

from test_rex_direct import (Instance, NOT_OWNED, Stub, announced, free_port, local_address,
                             setup, wait_for)


def main():
    route = json.load(open(os.path.join(os.path.dirname(__file__), "fixtures", "vps_route.json")))[0]
    assert local_address() == route["prefsrc"], "run in the isolated namespace above"
    stub = Stub(free_port(), NOT_OWNED)
    stub.status = 403
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    register = "http://127.0.0.1:%d/api/rex-direct/register" % stub.server_address[1]
    try:
        for host, explicit in [("0.0.0.0", None), (route["prefsrc"], None),
                               ("0.0.0.0", "https://example.test:443")]:
            with tempfile.TemporaryDirectory() as work:
                directory = os.path.join(work, "claimed")
                setup(directory)
                with stub.lock:
                    stub.records = []
                port = free_port()
                extra = ["--host", host]
                if explicit:
                    extra += ["--announce-url", explicit]
                instance = Instance(directory, port, stub.server_address[1], register, extra=extra,
                                    connect_host=host if host != "0.0.0.0" else "127.0.0.1")
                try:
                    puts = wait_for(lambda: announced(stub), 6)
                    posts = stub.taken("/api/rex-direct/register")
                    assert posts and "lanIp" not in json.loads(posts[0]["body"])
                    expected = explicit or "https://%s:%d" % (route["prefsrc"], port)
                    assert puts and all(row == [expected] for row in puts), (host, expected, puts)
                    print("claimed, provider 403, device PUT", host, puts)
                finally:
                    instance.stop()
    finally:
        stub.shutdown()


if __name__ == "__main__":
    main()
