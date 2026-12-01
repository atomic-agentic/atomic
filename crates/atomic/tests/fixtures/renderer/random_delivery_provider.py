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
elif message["method"] == "inspect":
    with open("wire-inspects.ndjson", "a") as arrivals:
        arrivals.write(json.dumps(message) + "\n")

selection = pathlib.Path("interrupt-slot")
if message["method"] != "apply" or not selection.exists() or selection.read_text() != message["slot"]:
    runpy.run_path("counting-provider.py", run_name="__main__")
else:
    parent = os.getppid()
    with open("paused-provider.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        pathlib.Path("paused-provider.ready").touch()
        if pathlib.Path("pause-before-mutation").exists():
            # The live-holder test proves refusal with the original Apply parked.
            # Its process-stop and competing CLI bounds both fit within this
            # window and within the adapter's 30-second production limit.
            deadline = time.monotonic() + 25
            release = pathlib.Path("release-paused-provider")
            while os.getppid() == parent and not release.is_file():
                if time.monotonic() >= deadline:
                    sys.exit("timed out waiting to apply the paused provider request")
                time.sleep(0.02)
            if os.getppid() == parent:
                runpy.run_path("counting-provider.py", run_name="__main__")
        else:
            # The crash driver draws a time independently of application state.
            # The fake may commit during this window, but its response stays here.
            deadline = time.monotonic() + 12
            time.sleep(0.08)
            if os.getppid() == parent:
                sys.stdout = io.StringIO()
                runpy.run_path("counting-provider.py", run_name="__main__")
                # Linux's delivery runner requests SIGKILL on parent death.
                # Poll too, so a missing signal cannot strand this test.
                while os.getppid() == parent and time.monotonic() < deadline:
                    time.sleep(0.02)
