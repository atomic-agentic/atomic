#!/usr/bin/python3
# SPDX-License-Identifier: Apache-2.0
"""Delay one delivery response while reusing the ordinary counting provider."""

import fcntl
import io
import json
import os
import pathlib
import runpy
import sys
import time

wire = sys.stdin.read()
message = json.loads(wire)
sys.stdin = io.StringIO(wire)
if message["method"] == "apply":
    with open("wire-applies.ndjson", "a") as arrivals:
        arrivals.write(json.dumps(message) + "\n")

selection = pathlib.Path("interrupt-slot")
if message["method"] != "apply" or not selection.exists() or selection.read_text() != message["slot"]:
    runpy.run_path("counting-provider.py", run_name="__main__")
else:
    parent = os.getppid()
    with open("paused-provider.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        pathlib.Path("paused-provider.ready").touch()
        # The driver draws a time without observing application or receipt state.
        # The real provider can commit during this window, but no response is
        # released back to the CLI. Its inherited stdout stays buffered here.
        time.sleep(0.08)
        if os.getppid() == parent:
            captured = io.StringIO()
            sys.stdout = captured
            runpy.run_path("counting-provider.py", run_name="__main__")
            # Linux's delivery process runner requests SIGKILL when its parent
            # dies. Poll too, so a missing signal cannot strand this test.
            deadline = time.monotonic() + 12
            while os.getppid() == parent and time.monotonic() < deadline:
                time.sleep(0.02)
