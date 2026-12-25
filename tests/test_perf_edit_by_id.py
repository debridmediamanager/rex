#!/usr/bin/env python3
"""Editing one item by its id reads that item, not its library.

An edit dialog saves an episode as `PUT /library/sections/{n}/all?type=4&id={key}&title.value=...`.
rex listed every episode of the section before looking at the `id`, each read from the state file,
then used only the one named: on rex-fun (2026-12-25) renaming one episode logged `rows: 37147 read
from the file in 60.4s`, and every other request, a playing client's timeline included, waited five
minutes behind it.

The library is `test_perf_listing_window.py`'s (thousands of episode rows), given to a server keeping
its state in a file and served by a second one started on that file, as the production server
restarts. What it reads to answer is what `--verbose` logs (`rows: N read`).

    python3 tests/test_perf_edit_by_id.py
"""
import os
import re
import shutil
import sys
import tempfile
import time
import urllib.parse

from music_rig import check, results
from test_perf_listing_window import catalog
from test_perf_stream_levels import request, serve, stop

NOWHERE = "http://127.0.0.1:9"


def rows_read(log_path, work):
    """What `work` answers, and how many rows the server read from its file for it."""
    before = os.path.getsize(log_path)
    answer = work()
    time.sleep(0.5)  # the read count is logged as the request ends
    with open(log_path, "rb") as handle:
        handle.seek(before)
        logged = handle.read().decode(errors="replace")
    return answer, sum(int(count) for count in re.findall(r"rows: (\d+) read from the file", logged))


def main():
    work = tempfile.mkdtemp(prefix="rex-edit-id-")
    path, episodes = catalog(work)
    state = os.path.join(work, "state.db")
    log_path = os.path.join(work, "server.log")
    running = []
    try:
        with open(log_path, "ab") as log:
            process, port = serve(path, state, log, NOWHERE)
            running.append(process)
            sections = request(port, "/library/sections")[1]["MediaContainer"]["Directory"]
            section = next(s["key"] for s in sections if s["type"] == "show")
            stop(running.pop())
            process, port = serve(path, state, log, NOWHERE)
            running.append(process)

        def page(start, size):
            return request(port, "/library/sections/%s/all?type=4&X-Plex-Container-Start=%d&X-Plex-Container-Size=%d"
                           % (section, start, size))[1]["MediaContainer"]["Metadata"]

        def title(key):
            return request(port, "/library/metadata/%s" % key)[1]["MediaContainer"]["Metadata"][0]["title"]

        def rename(ids, name):
            return request(port, "/library/sections/%s/all?%s" % (section, urllib.parse.urlencode(
                {"type": 4, "id": ids, "title.value": name, "title.locked": 1})), "PUT")[0]

        one, two, other = [row["ratingKey"] for row in page(episodes // 2, 3)]
        kept = title(other)
        status, read = rows_read(log_path, lambda: rename(one, "Renamed"))
        check("one episode of %d is renamed by its id" % episodes, status == 200 and title(one) == "Renamed", status)
        check("renaming it read %d of the library's rows; at most its own family" % read, read <= 10, read)
        status, read = rows_read(log_path, lambda: rename("%s,%s" % (one, two), "Both"))
        check("a comma list renames each it names", status == 200 and [title(one), title(two)] == ["Both"] * 2, status)
        check("renaming two read %d rows" % read, read <= 20, read)
        check("the episode beside them keeps its title", title(other) == kept, title(other))
    finally:
        for process in running:
            stop(process)
        shutil.rmtree(work, ignore_errors=True)
    print("\n%d/%d passed" % (sum(results), len(results)))
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
