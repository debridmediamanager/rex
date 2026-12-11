#!/usr/bin/env python3
"""`REX_CLAIM`: an unclaimed rex redeems a claim code from its environment as it starts.

A hosted install's owner reaches rex only through a reverse proxy, which the unclaimed gate
refuses a claim from. The variable stays set long after its code is dead and a container
restarts by itself, so no code may reach plex.tv twice (repeated exchanges reset an account's
tokens on 2026-09-11), and no failure may stop rex, which would be restarted into the same one.

plex.tv is test_plextv's stub.

    python3 tests/test_startup_claim.py
"""
import json
import os
import shutil
import sys
import tempfile
import threading
import time

import test_plextv as plextv
from test_plextv import CATALOG, CLAIM_TOKEN, MACHINE, NEW_CLAIM_TOKEN, SERVER_TOKEN, Instance, Stub, check, container, truthy, wait_for
from test_ports import free_port

EXCHANGE = "/api/claim/exchange"
WRONG = "claim-STUB-EXPIRED"


def main():
    stub = Stub(free_port())
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    directories = []

    def fresh(machine=MACHINE):
        directory = tempfile.mkdtemp(prefix="rex-startup-claim-")
        directories.append(directory)
        with open(CATALOG) as handle:
            catalog = json.load(handle)
        catalog["machineIdentifier"] = machine
        with open(os.path.join(directory, "catalog.json"), "w") as handle:
            json.dump(catalog, handle)
        return directory

    def start(directory, code):
        stub.clear()
        return Instance(directory, free_port(), stub.server_address[1], plex_token=None, announce=None,
                        env_extra={"REX_CLAIM": code})

    def exchanges():
        return [dict(r["query"]).get("token") for r in stub.taken("plex.tv", EXCHANGE, "POST")]

    def claimed(instance):
        return truthy(container(instance.request("GET", "/identity")[1]).get("claimed"))

    def settled():
        """The code a start was to send is sent within a second; what it must not send is waited for."""
        time.sleep(3)
        return exchanges()

    try:
        # -- a code claims, once --------------------------------------------------------
        home = fresh()
        rex = start(home, "  %s\n" % CLAIM_TOKEN)
        check("an unclaimed start claims with the code in REX_CLAIM", wait_for(lambda: claimed(rex), 15))
        check("it is exchanged once, without the spaces around it", settled() == [CLAIM_TOKEN], exchanges())
        releases = stub.taken("plex.tv", "/api/downloads/5.json", "GET")
        sent = stub.taken("plex.tv", EXCHANGE, "POST")
        check("after plex.tv's release list is read", releases and sent and releases[0]["at"] < sent[0]["at"])
        check("and rex registers as after any claim",
              wait_for(lambda: len(stub.taken("plex.tv", "/servers.xml", "POST")) == 1, 10),
              [(r["method"], r["path"]) for r in stub.records])
        check("the claimed server takes its own token",
              rex.request("GET", "/library/sections", token=SERVER_TOKEN)[0] == 200)
        check("the code is not in the log, nor kept on disk",
              CLAIM_TOKEN not in rex.output()
              and CLAIM_TOKEN not in open(os.path.join(home, "claim_state.json")).read())
        rex.stop()

        rex = start(home, CLAIM_TOKEN)
        check("a restart with the code still set exchanges nothing and stays claimed",
              settled() == [] and claimed(rex), exchanges())
        rex.stop()
        rex = start(home, NEW_CLAIM_TOKEN)
        check("nor does a claimed start given another code", settled() == [] and claimed(rex), exchanges())
        rex.stop()

        # The claim's device removed on plex.tv: a start drops the claim, the spent code stays set.
        state = json.load(open(os.path.join(home, "claim_state.json")))
        state["token"] = None
        json.dump(state, open(os.path.join(home, "claim_state.json"), "w"))
        rex = start(home, CLAIM_TOKEN)
        check("a start whose claim is gone does not send the spent code again",
              settled() == [] and not claimed(rex), exchanges())
        check("and says to copy a new one", "REX_CLAIM holds a code rex already used" in rex.output(), rex.output()[-400:])
        rex.stop()
        rex = start(home, NEW_CLAIM_TOKEN)
        check("a new code claims it", wait_for(lambda: claimed(rex), 15) and settled() == [NEW_CLAIM_TOKEN], exchanges())
        rex.stop()

        # -- a code plex.tv refuses -----------------------------------------------------
        away = fresh()
        rex = start(away, WRONG)
        check("a refused code is sent once and leaves rex running unclaimed",
              wait_for(exchanges, 10) and settled() == [WRONG] and not claimed(rex), exchanges())
        check("the log says why, without the code",
              "claim exchange failed" in rex.output() and WRONG not in rex.output(), rex.output()[-400:])
        check("it still takes a claim by hand",
              rex.request("POST", "/myplex/claim?token=claim-ALSO-WRONG")[0] == 500 and len(exchanges()) == 2, exchanges())
        rex.stop()
        rex = start(away, WRONG)
        check("a restart does not send the refused code again", settled() == [] and not claimed(rex), exchanges())
        rex.stop()

        # -- nothing to send ------------------------------------------------------------
        for label, code, machine in (("an empty REX_CLAIM", " ", MACHINE),
                                     ("one that is no claim code", "changeme", MACHINE),
                                     ("a placeholder machineIdentifier", CLAIM_TOKEN, "0" * 40)):
            rex = start(fresh(machine), code)
            check("%s sends nothing, and rex runs" % label, settled() == [] and not claimed(rex), exchanges())
            rex.stop()

        # An attempt that cannot be written down is not made.
        sealed = fresh()
        os.mkdir(os.path.join(sealed, "claim_state.json"))
        rex = start(sealed, CLAIM_TOKEN)
        check("with claim_state.json unwritable nothing is sent, and rex runs",
              settled() == [] and not claimed(rex), exchanges())
        rex.stop()
    finally:
        stub.shutdown()
        for directory in directories:
            shutil.rmtree(directory, ignore_errors=True)
    print("\n%d/%d passed" % (sum(plextv.results), len(plextv.results)))
    return 0 if all(plextv.results) else 1


if __name__ == "__main__":
    sys.exit(main())
